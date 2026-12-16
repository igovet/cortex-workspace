//! Durable command identities, private full output and owner-only running handles.
//! Brokered execution runs under Landlock (native_command_live); host routing requires the outside-command policy.
use crate::{
    native_command_supervisor::StopReason,
    native_owner_controls::{requested_stop, StopOrigin},
    native_project::{digest, safe, writable},
    native_sessions::ClientPermissions,
};
use cortex_core::{
    access,
    channels::{self, Credential, Identity},
    lifecycle::{self, waits},
    scheduler::policy,
    store::{executor::StoreExecutor, CommandObservationEvent},
    CoreError, CoreResult, Store,
};
use cortex_engine::engine::PermissionDecision;
use rusqlite::OptionalExtension;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    os::{
        fd::{AsRawFd, RawFd},
        unix::{
            fs::{DirBuilderExt, OpenOptionsExt},
            net::UnixStream,
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    sync::{watch, Mutex},
};
mod check_reuse;
#[cfg(test)]
mod park_tests;
pub(super) type Running =
    Arc<Mutex<std::collections::HashMap<String, crate::native_owner_controls::RunningCommand>>>;
/// References of command calls still running in this process, from before their
/// intent row until the call returns (or its future is dropped). The re-settle of
/// orphaned receipts never touches them.
static IN_FLIGHT: std::sync::Mutex<std::collections::BTreeSet<String>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());
pub(super) struct Flight(String);
impl Flight {
    pub(super) fn new(reference: &str) -> Self {
        IN_FLIGHT
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(reference.to_owned());
        Self(reference.to_owned())
    }
}
impl Drop for Flight {
    fn drop(&mut self) {
        IN_FLIGHT
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}
pub(super) fn in_flight(reference: &str) -> bool {
    IN_FLIGHT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(reference)
}
pub(super) const OUTSIDE_LAUNCH_PROTOCOL: &str = "host_supervisor_v1";

/// A durable finish prevents a no-launch decision even without an exit code.
/// Conflicting or repeated evidence cannot identify a single outcome.
pub(super) fn recorded_exit_tx(
    db: &rusqlite::Connection,
    task: &str,
    actor: &str,
    key: &str,
    reference: &str,
) -> CoreResult<Option<Option<i64>>> {
    let mut statement = db.prepare(
        "SELECT json_extract(payload_json,'$.receipt.observation.exit_code'),
                json_extract(payload_json,'$.receipt.request_key'),
                json_extract(payload_json,'$.receipt.channel_id'),
                json_extract(payload_json,'$.receipt.operation')
         FROM runtime_events WHERE task_id=? AND type='NATIVE_COMMAND_FINISHED'
           AND json_extract(payload_json,'$.receipt.tool_call_ref')=? LIMIT 2",
    )?;
    let mut rows = statement.query((task, reference))?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let code = row.get(0)?;
    let operation = row.get::<_, Option<String>>(3)?;
    if row.get::<_, Option<String>>(1)?.is_some_and(|k| k != key)
        || row.get::<_, Option<String>>(2)?.is_some_and(|c| c != actor)
        || rows.next()?.is_some()
    {
        return Err(CoreError::Refused("command_outcome_unknown"));
    }
    // Older finishes only carry a reference. Resolve it to exactly one command
    // request before using it, even when the process record was lost.
    let bound: bool = db.query_row(
        "SELECT count(*)=1 AND count(*) FILTER (WHERE actor=? AND request_key=?
            AND (? IS NULL OR operation=?))=1
         FROM runtime_requests WHERE task_id=?
           AND operation IN ('command_run','outside_command','project_git')
           AND json_extract(result_json,'$.tool_call_ref')=?",
        (actor, key, &operation, &operation, task, reference),
        |r| r.get(0),
    )?;
    if !bound {
        return Err(CoreError::Refused("command_outcome_unknown"));
    }
    Ok(Some(code))
}

/// Reject command arguments which themselves carry credentials before they can
/// enter a request row, event, or launch receipt.  Credential references are
/// deliberately not matched here: the trusted credential route uses opaque
/// references and resolves the secret inside the supervisor.

/// Settles a `command_run`/`outside_command` receipt whose outcome was never
/// recorded: `settled:true` with `complete:false` and the failure, never a success.
/// `command_not_started` means the payload provably never launched; any other
/// failure leaves the outcome unknown (`outcome:"unknown"`). Only an unsettled,
/// incomplete row bound to `reference` changes; returns whether it did. A finish
/// event is added unless that command already has one.
pub(super) fn settle_unrecorded_tx(
    db: &rusqlite::Connection,
    task: &str,
    actor: &str,
    key: &str,
    reference: Option<&str>,
    failure: &str,
    exit_code: Option<i64>,
    evidence: &str,
    cause: Option<&str>,
    timings: &Value,
) -> CoreResult<bool> {
    let row: Option<(String, String)> = db.query_row("SELECT operation,result_json FROM runtime_requests
        WHERE task_id=? AND actor=? AND request_key=? AND operation IN ('command_run','outside_command','project_git') AND (operation!='project_git' OR json_type(result_json,'$.checkout')='object')",
        (task, actor, key), |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    let Some((operation, raw)) = row else {
        return Ok(false);
    };
    let mut value: Value = serde_json::from_str(&raw)?;
    if value["settled"] == true || value["complete"] == true {
        return Ok(false);
    }
    if value["tool_call_ref"].as_str() != reference {
        return Err(CoreError::Refused("command_handle_identity_mismatch"));
    }
    let finished = match reference {
        Some(reference) => recorded_exit_tx(db, task, actor, key, reference)?,
        None => None,
    };
    let (failure, exit_code, evidence, cause) = match finished {
        Some(code) => ("outcome_not_recorded", code, "finished_receipt", None),
        None => (failure, exit_code, evidence, cause),
    };
    let started = failure != "command_not_started";
    let object = value
        .as_object_mut()
        .ok_or(CoreError::Refused("invalid_command_receipt"))?;
    for (field, entry) in [
        ("settled", json!(true)),
        ("complete", json!(false)),
        ("failure", json!(failure)),
        ("exit_code", json!(exit_code)),
        (
            "outcome",
            json!(if started { "unknown" } else { "not_started" }),
        ),
        (
            "launched",
            match failure {
                "command_not_started" => json!(false),
                "command_capture_failed" => json!(true),
                _ => Value::Null,
            },
        ),
        ("settlement_evidence", json!(evidence)),
    ] {
        object.insert(field.to_owned(), entry);
    }
    // A not-started receipt always names why: the caller's cause, else the settlement evidence.
    let cause = cause.or((!started).then_some(evidence).filter(|e| !e.is_empty()));
    if let Some(cause) = cause {
        // Why the payload never left preparation: a fixed reason code.
        object.insert("cause".to_owned(), json!(cause));
        // The reply itself says that nothing ran and how to retry, so a model
        // paces its retries instead of repeating them back to back.
        if let Some(guidance) = (!started)
            .then(|| crate::native_tool_errors::not_started_guidance(cause))
            .flatten()
        {
            object.insert("message".to_owned(), json!(guidance));
            object.insert("retry_request_key".to_owned(), json!("fresh"));
        }
    }
    if operation == "outside_command" {
        value["output_complete"] = json!(false);
        value["reply"] = crate::native_sources::reply(value.clone());
    }
    db.execute(
        "UPDATE runtime_requests SET result_json=? WHERE task_id=? AND actor=? AND request_key=? AND result_json=?",
        (value.to_string(), task, actor, key, &raw),
    )?;
    if finished.is_none() {
        let mut observation = value.clone();
        if let Some(o) = observation.as_object_mut() {
            o.remove("output");
            o.remove("handle");
            o.remove("reply");
            if timings.is_object() {
                o.insert("timings".into(), timings.clone());
            }
        }
        // A payload that never left preparation changed nothing; a run with an
        // unknown outcome has no record of what it changed.
        crate::native_change_set::add(
            &mut observation,
            &if started {
                crate::native_change_set::incomplete("outcome_unknown")
            } else {
                crate::native_change_set::unchanged("not_launched")
            },
        );
        lifecycle::event_tx(
            db,
            task,
            "NATIVE_COMMAND_FINISHED",
            json!({"receipt":{
            "tool_call_ref":reference,"argv":value["argv"],"channel_id":actor,"request_key":key,"operation":operation,
            "observation":observation}}),
        )?;
        if let Some(reference) = reference {
            crate::owner_command_output::coordinator_marker(db, task, actor, reference, "failed")?;
        }
    }
    Ok(true)
}
/// Retain value-free provenance when a launch or settlement fails. A store failure
/// can also prevent recording the diagnostic; the original error still propagates.
pub(super) async fn record_failure(
    ex: &StoreExecutor,
    credential: &Credential,
    key: &str,
    phase: &'static str,
    error: &CoreError,
) {
    let class = match error {
        CoreError::Io(e) => format!("io_{:?}", e.kind()),
        CoreError::Sql(rusqlite::Error::SqliteFailure(e, _)) => format!("sqlite_{:?}", e.code),
        CoreError::Sql(_) => "sqlite".into(),
        CoreError::Refused(
            code @ ("invalid_cwd"
            | "command_output_create_failed"
            | "output_integrity_mismatch"
            | "command_handle_identity_mismatch"),
        ) => (*code).into(),
        _ => return,
    };
    let c = credential.clone();
    let key = key.to_owned();
    if let Ok(receiver) = ex.write(move |db| {
        let i = channels::authenticate(db,&c.channel_id,c.secret(),true)?;
        let reference: Option<String> = db.query_row("SELECT json_extract(result_json,'$.tool_call_ref') FROM runtime_requests WHERE task_id=? AND actor=? AND request_key=? AND operation='command_run'",(&i.task,&c.channel_id,&key),|r|r.get(0)).optional()?.flatten();
        let observed = match &reference {
            None => "before_command_intent",
            Some(reference) => {
                let launched: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='NATIVE_COMMAND_PROCESS' AND json_extract(payload_json,'$.ref')=?)",(&i.task,reference),|r|r.get(0))?;
                if launched { "after_process_registration" } else { "after_command_intent" }
            }
        };
        lifecycle::event_tx(db,&i.task,"NATIVE_COMMAND_DIAGNOSTIC",json!({"class":class,"phase":phase,"stage":observed,"channel_id":c.channel_id,"ref":reference}))?;
        Ok(())
    }) { let _ = receiver.await; }
}
pub(super) async fn check_digest(root: PathBuf, argv: &[String]) -> Option<String> {
    // Reads/no-ops need no binding. An unproved inline shell can only use it
    // to close its own failed history.
    if !cortex_core::lifecycle::completion::observes_check_revision(argv) {
        return None;
    }
    // The project digest alone: the same value `observe` returns, without listing
    // or visiting Git-ignored files (a dependency or media folder can hold most of a
    // project's entries).
    crate::native_effects::observe_digest(root).await.ok()
}
pub(super) fn supports(n: &str) -> bool {
    matches!(n, "command_run" | "project_git")
}
fn create_command_output(output_dir: &std::path::Path, file: &str) -> CoreResult<File> {
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(output_dir.join(file))
        .map_err(|_| CoreError::Refused("command_output_create_failed"))
}
async fn recv<T>(r: tokio::sync::oneshot::Receiver<CoreResult<T>>) -> CoreResult<T> {
    r.await
        .map_err(|_| CoreError::Refused("native_host_closed"))?
}
pub(super) fn fingerprint(file: &mut File) -> CoreResult<(String, u64)> {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    let mut count = 0;
    let mut chunk = [0; 65536];
    file.seek(SeekFrom::Start(0))?;
    loop {
        let n = file.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        count += n as u64;
        hash.update(&chunk[..n]);
    }
    Ok((format!("{:x}", hash.finalize()), count))
}
/// Retain oversized authorized read replies, without clipping their JSON content.
pub(super) fn defer_json(store: &Store, i: &Identity, value: Value) -> CoreResult<Value> {
    let bytes = serde_json::to_vec(&value)?;
    if bytes.len() <= 32768 {
        return Ok(value);
    }
    retain_json(
        store,
        i,
        &bytes,
        i.assignment.as_deref().unwrap_or("coordinator"),
        false,
        None,
    )
}

/// Retain the exact bytes measured for delivery. Skill readback stays with
/// the exact channel and reuses an identical body.
pub(super) fn retain_tool_json(
    store: &Store,
    i: &Identity,
    credential: &Credential,
    bytes: &[u8],
    skill: bool,
) -> CoreResult<Value> {
    let scope = skill
        .then_some(credential.channel_id.as_str())
        .or(i.assignment.as_deref())
        .unwrap_or("coordinator");
    retain_json(store, i, bytes, scope, skill, Some(credential))
}

fn retain_json(
    store: &Store,
    i: &Identity,
    bytes: &[u8],
    scope: &str,
    skill: bool,
    credential: Option<&Credential>,
) -> CoreResult<Value> {
    let hash = digest(bytes);
    let result = |id| {
        json!({"deferred":true,"large_output_id":id,"byte_count":bytes.len(),
        "encoding":"utf-8","complete":false,"reason":"response_exceeds_inline_budget","result_sha256":hash})
    };
    if skill {
        let existing: Option<String> = store.read(|db| {
            Ok(db.query_row(
            "SELECT id FROM large_outputs WHERE task_id=? AND owner_scope=? AND source_ref=?
             AND byte_count=? AND filename GLOB 'skill-*' AND source_kind='tool_result'
             ORDER BY id LIMIT 1",
            (&i.task, scope, &hash, bytes.len() as i64), |r| r.get(0),
        ).optional()?)
        })?;
        if let Some(id) = existing {
            return Ok(result(id));
        }
    }
    let dir = store.key().directory().join(&i.task).join(".native-output");
    cortex_core::store::locks::private_directory(&store.key().directory().join(&i.task), true)?;
    cortex_core::store::locks::private_directory(&dir, true)?;
    let prefix = if skill { "lo_s_" } else { "lo_" };
    let id = format!("{prefix}{}", &crate::native_effects::identity()?[..12]);
    let filename = if skill {
        format!("skill-{id}.bin")
    } else {
        format!("{id}.bin")
    };
    let (mut file, mut output) = UncommittedOutput::create(&dir, &filename)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    File::open(&dir)?.sync_all()?;
    let mut inserted = false;
    let committed = store.write(|db| {
        if let Some(c) = credential {
            let current = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
            if &current != i {
                return Err(CoreError::Refused("channel_identity_changed"));
            }
        }
        db.execute(
            "INSERT INTO large_outputs VALUES (?,?,?,'tool_result',?,?,?,?,NULL,NULL,NULL,?)",
            rusqlite::params![
                id,
                i.task,
                scope,
                hash,
                filename,
                bytes.len() as i64,
                0,
                cortex_core::now()
            ],
        )?;
        inserted = true;
        Ok(())
    });
    // A failed head sync or projection commit can follow durable publication.
    // Remove a prepared body only when the index definitely does not own it.
    if committed.is_ok()
        || inserted
            && !matches!(
                store.read(|db| Ok(db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM large_outputs WHERE task_id=? AND filename=?)",
                    (&i.task, &filename),
                    |row| row.get::<_, bool>(0),
                )?)),
                Ok(false)
            )
    {
        output.retain();
    }
    committed?;
    Ok(result(id))
}
pub(super) fn read_output(
    store: &Store,
    i: &Identity,
    c: &Credential,
    args: &Value,
    batched: bool,
) -> CoreResult<Value> {
    read_output_with_integrity(store, i, c, args, batched, false)
}

/// Acceptance depends on the whole artifact, even when only receipt metadata is used.
pub(super) fn verify_output(
    store: &Store,
    i: &Identity,
    c: &Credential,
    id: &str,
) -> CoreResult<Value> {
    read_output_with_integrity(
        store,
        i,
        c,
        &json!({"large_output_id":id,"limit":1}),
        false,
        true,
    )
}

/// A terminal output must identify one command and its reference must, in
/// turn, identify that same request on the original channel.
fn command_for_output(
    db: &rusqlite::Connection,
    task: &str,
    channel: &str,
    id: &str,
) -> CoreResult<Option<waits::CommandReceipt>> {
    let reference: Option<String> = db.query_row(
        "SELECT min(coalesce(json_extract(result_json,'$.tool_call_ref'),
                            json_extract(result_json,'$.reply.structuredContent.tool_call_ref')))
         FROM runtime_requests WHERE task_id=?1 AND actor=?2
           AND operation IN ('command_run','outside_command')
           AND (json_extract(result_json,'$.large_output_id')=?3 OR
                (operation='outside_command' AND json_extract(result_json,'$.reply.structuredContent.large_output_id')=?3))
           AND EXISTS (SELECT 1 FROM large_outputs WHERE task_id=?1 AND id=?3
                       AND owner_scope=?2 AND source_kind='terminal')
         HAVING count(*)=1",
        (task, channel, id),
        |r| r.get::<_, Option<String>>(0),
    ).optional()?.flatten();
    let Some(reference) = reference else {
        return Ok(None);
    };
    Ok(waits::command_receipt(db, task, channel, &reference)?
        .filter(|row| row.operation != "project_git" && row.record["large_output_id"] == id))
}

fn checkpoint_output(
    db: &rusqlite::Connection,
    task: &str,
    assignment: &str,
    owner: &str,
    id: &str,
) -> CoreResult<bool> {
    let Some(row) = command_for_output(db, task, owner, id)? else {
        return Ok(false);
    };
    if row.record["complete"] != true
        || (row.operation == "outside_command" && row.record["settled"] != true)
    {
        return Ok(false);
    }
    // Older checkpoints omitted the output ID. Even then the original
    // request key, channel and reference must all identify this output.
    Ok(db.query_row(
        "SELECT count(*)=1 FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
         JOIN trusted_channels old ON old.task_id=n.task_id AND old.channel_id=?3
             AND old.role='worker' AND old.revoked_at IS NOT NULL
         JOIN runtime_events w ON w.task_id=n.task_id AND w.type='WORKER_WAIT_CHANGED'
             AND w.actor='runtime'
             AND json_extract(w.payload_json,'$.kind')='dependency'
             AND json_extract(w.payload_json,'$.status')='continued'
             AND json_extract(w.payload_json,'$.revision')=n.revision
             AND json_extract(w.payload_json,'$.node_id')=n.node_id
             AND json_extract(w.payload_json,'$.resumed_assignment')=n.assignment_ref
             AND json_extract(w.payload_json,'$.assignment_ref')=old.assignment_id
             AND json_extract(w.payload_json,'$.attempt_id')=old.attempt_id
             AND json_extract(w.payload_json,'$.channel_id')=old.channel_id
         JOIN json_each(w.payload_json,'$.command_receipts') saved
         WHERE n.task_id=?1 AND n.revision=t.revision AND n.assignment_ref=?2
             AND n.status='running' AND n.result_json IS NULL
             AND json_extract(saved.value,'$.request_key')=?4
             AND json_extract(saved.value,'$.tool_call_ref')=?5
             AND coalesce(json_extract(saved.value,'$.large_output_id'),?6)=?6",
        (
            task,
            assignment,
            owner,
            row.request_key,
            row.record["tool_call_ref"].as_str(),
            id,
        ),
        |r| r.get(0),
    )?)
}

fn read_output_with_integrity(
    store: &Store,
    i: &Identity,
    c: &Credential,
    args: &Value,
    batched: bool,
    verify_whole: bool,
) -> CoreResult<Value> {
    let id = args["large_output_id"]
        .as_str()
        .ok_or(CoreError::Refused("invalid_output"))?;
    let scope = i.assignment.as_deref().unwrap_or("coordinator");
    // Recovery and dependency checkpoints grant read access to exact receipts.
    // The previous channel keeps ownership.
    let (file,count,hash,kind,truncated,code,signal,failure):(String,i64,Option<String>,String,bool,Option<i64>,Option<String>,Option<String>)=store.read(|db| {
        let (output,owner,allowed) = db.query_row(
            "SELECT filename,byte_count,source_ref,source_kind,truncated,exit_code,signal,failure,owner_scope,
             (owner_scope=?3 OR owner_scope=?4 OR EXISTS(
                 SELECT 1 FROM trusted_channels old WHERE old.task_id=l.task_id
                 AND old.channel_id=l.owner_scope AND ((?4='coordinator' AND old.role='coordinator') OR old.assignment_id=?5)
             ) OR (?6 AND l.source_kind='terminal' AND EXISTS(
                 SELECT 1 FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
                 JOIN runtime_events retry ON retry.id=(
                     SELECT max(r.id) FROM runtime_events r
                     WHERE r.task_id=n.task_id AND r.type='ASSIGNMENT_RETRIED'
                     AND json_extract(r.payload_json,'$.node')=n.node_id
                     AND json_extract(r.payload_json,'$.revision')=n.revision
                 )
                 JOIN trusted_channels old ON old.task_id=n.task_id AND old.channel_id=l.owner_scope
                     AND old.assignment_id=json_extract(retry.payload_json,'$.previous_assignment')
                     AND old.role='worker' AND old.revoked_at IS NOT NULL
                 JOIN runtime_events w ON w.id=(
                     SELECT max(h.id) FROM runtime_events h
                     WHERE h.task_id=n.task_id AND h.type='WORKER_WAIT_CHANGED' AND h.id<retry.id
                     AND json_extract(h.payload_json,'$.reason')='command_continuation_interrupted'
                     AND json_extract(h.payload_json,'$.status')='orphaned'
                     AND json_extract(h.payload_json,'$.kind')='command'
                     AND json_extract(h.payload_json,'$.node_id')=n.node_id
                     AND json_extract(h.payload_json,'$.revision')=n.revision
                     AND json_extract(h.payload_json,'$.assignment_ref')=old.assignment_id
                     AND json_extract(h.payload_json,'$.attempt_id')=old.attempt_id
                     AND json_extract(h.payload_json,'$.channel_id')=old.channel_id
                 )
                     AND json_extract(w.payload_json,'$.command_outcome.large_output_id')=l.id
                 WHERE n.task_id=l.task_id AND n.revision=t.revision AND n.assignment_ref=?5
                     AND n.status='running' AND n.result_json IS NULL
             )))
             FROM large_outputs l WHERE task_id=?1 AND id=?2
             AND (filename NOT GLOB 'skill-*' OR owner_scope=?3)",
            rusqlite::params![i.task,id,c.channel_id,scope,i.assignment,!verify_whole],
            |r| Ok(((r.get(0)?,r.get(1)?,r.get(2)?,r.get::<_,String>(3)?,r.get(4)?,r.get(5)?,r.get(6)?,r.get(7)?),
                r.get::<_,String>(8)?,r.get::<_,bool>(9)?)),
        ).optional()?.ok_or(CoreError::Refused("unknown_large_output_ref"))?;
        if !allowed && (verify_whole || output.3 != "terminal" || i.assignment.is_none()
            || !checkpoint_output(db, &i.task, scope, &owner, id)?) {
            return Err(CoreError::Refused("unknown_large_output_ref"));
        }
        Ok(output)
    })?;
    if let Some(binding) = hash
        .as_deref()
        .and_then(|h| h.strip_prefix("late_pending:"))
    {
        let owner: Option<Value> = serde_json::from_str(binding).ok();
        let live = owner
            .as_ref()
            .and_then(|v| u32::try_from(v["pid"].as_u64()?).ok())
            .and_then(process_identity);
        return Err(CoreError::Refused(if live.is_some() && live == owner {
            "late_output_pending"
        } else {
            "late_output_interrupted"
        }));
    }
    if file.contains('/') || file.contains("..") {
        return Err(CoreError::Refused("invalid_output"));
    }
    let offset = args["offset"].as_u64().unwrap_or(0);
    // A reader may see display text from another attempt. Supply a machine
    // reference only for a unique terminal receipt on this exact channel.
    let command_ref: Option<String> = if !verify_whole && kind == "terminal" {
        store
            .read(|db| command_for_output(db, &i.task, &c.channel_id, id))?
            .filter(|row| row.record["settled"] == true)
            .and_then(|row| row.record["tool_call_ref"].as_str().map(str::to_owned))
    } else {
        None
    };
    let limit = args["limit"].as_u64().unwrap_or(65536);
    // Both output and chunk carry the same bytes (one may be base64). Start with
    // at most half the item budget, then account for JSON escaping and metadata.
    let limit = if batched {
        limit.min((crate::native_batch::ITEM_BYTES / 2) as u64)
    } else {
        limit
    };
    let index = if !verify_whole && kind == "terminal" {
        let size =
            u64::try_from(count).map_err(|_| CoreError::Refused("output_integrity_mismatch"))?;
        store.read(|db| {
            crate::native_output_index::PageIndex::load(
                db,
                id,
                hash.as_deref(),
                size,
                offset,
                limit,
            )
        })?
    } else {
        None
    };
    let path = store
        .key()
        .directory()
        .join(&i.task)
        .join(".native-output")
        .join(&file);
    let (mut f, native) = match cortex_core::store::locks::open_private(&path, false, false) {
        Ok(file) => (file, true),
        Err(CoreError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound && index.is_none() => (
            cortex_core::store::locks::open_private(
                &store
                    .key()
                    .directory()
                    .join(&i.task)
                    .join("large_outputs")
                    .join(&file),
                false,
                false,
            )?,
            false,
        ),
        Err(e) => return Err(e),
    };
    let mut b = if let Some(index) = index {
        let size = f.metadata()?.len();
        index.read(&mut f, size)?
    } else if file.starts_with("skill-") {
        // The digest covers the same buffer from which the returned page is taken.
        // JSON escaping may expand the bounded UTF-8 skill body up to sixfold.
        const LIMIT: u64 = crate::native_skills::MAX_SKILL_BYTES * 6 + 4096;
        let mut bytes = Vec::new();
        f.take(LIMIT + 1).read_to_end(&mut bytes)?;
        if !native
            || bytes.len() as u64 > LIMIT
            || bytes.len() as i64 != count
            || hash.as_deref() != Some(digest(&bytes).as_str())
        {
            return Err(CoreError::Refused("output_integrity_mismatch"));
        }
        let start = offset.min(bytes.len() as u64) as usize;
        let end = offset.saturating_add(limit).min(bytes.len() as u64) as usize;
        bytes[start..end].to_vec()
    } else {
        let (actual, size) = fingerprint(&mut f)?;
        if size as i64 != count || native && hash.as_deref() != Some(&actual) {
            return Err(CoreError::Refused("output_integrity_mismatch"));
        }
        f.seek(SeekFrom::Start(offset.min(size)))?;
        let mut bytes = Vec::new();
        f.take(limit).read_to_end(&mut bytes)?;
        bytes
    };
    use base64::Engine;
    loop {
        let (chunk, encoding) = match std::str::from_utf8(&b) {
            Ok(s) => (s.to_owned(), "utf-8"),
            Err(_) => (
                base64::engine::general_purpose::STANDARD.encode(&b),
                "base64",
            ),
        };
        let end = offset + b.len() as u64;
        let mut page = json!({
            "id":id,"large_output_id":id,"offset":offset,"output":String::from_utf8_lossy(&b),
            "chunk":chunk,"encoding":encoding,"byte_count":count,"truncated":truncated,
            "exit_status":{"exit_code":code,"signal":signal},"failure":failure,
            // Public paged reads keep native paths opaque. The private whole
            // verification used by result admission exposes the digest so the
            // service can carry the exact verified artifact into core evidence.
            "source_kind":kind,"source_ref":if native {
                if verify_whole { json!(hash) } else { Value::Null }
            } else { json!(hash) },
            "integrity_verified":native,"next_offset":if end<count as u64{json!(end)}else{Value::Null},
            "complete":offset==0&&b.len() as i64==count
        });
        if let Some(reference) = command_ref
            .as_deref()
            .filter(|_| native)
            .and_then(CommandReference::parse)
        {
            page["tool_call_ref"] = json!(reference.as_str());
        } else if !verify_whole && matches!(kind.as_str(), "terminal" | "tool_result") {
            page["command_reference_available"] = json!(false);
        }
        if !batched || serde_json::to_vec(&page)?.len() <= crate::native_batch::ITEM_BYTES {
            return Ok(crate::native_sources::reply(page));
        }
        // Never spill retained output again, or return an empty page while bytes
        // remain. If even one byte cannot fit, the metadata is genuinely oversized.
        if b.len() <= 1 {
            return Err(CoreError::Refused("result_too_large"));
        }
        b.truncate(b.len() / 2);
    }
}
/// A private scratch directory removed when the host command ends.
struct ScratchDir(PathBuf);
impl ScratchDir {
    fn create(parent: &Path) -> CoreResult<Self> {
        let path = parent.join(format!(
            "cortex-outside-{}",
            crate::native_effects::identity()?
        ));
        std::fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }
}
impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
/// An output file created for an intent becomes durable only when its index
/// and receipt commit. Clean up this exact file on failed preparation or commit.
struct UncommittedOutput(Option<PathBuf>);
impl UncommittedOutput {
    fn create(dir: &Path, filename: &str) -> CoreResult<(File, Self)> {
        let file = create_command_output(dir, filename)?;
        Ok((file, Self(Some(dir.join(filename)))))
    }

    fn retain(&mut self) {
        self.0.take();
    }
}
impl Drop for UncommittedOutput {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}
/// Called only after native_access commits consent for the exact request.
#[allow(clippy::too_many_arguments)]
/// The only remaining guard on a host command: deleting or overwriting a live Cortex store
/// file (`.cortex/*.sqlite3*`, `.cortex-dev/*.sqlite3*`) named in the argv.
fn seals_live_store(argv: &[String]) -> bool {
    let names_store = |t: &str| {
        t.contains("cortex.sqlite3")
            && (t.contains(".cortex/")
                || t.contains(".cortex-dev/")
                || t.starts_with("cortex.sqlite3"))
    };
    let destructive = |t: &str| {
        let base = t.rsplit('/').next().unwrap_or(t);
        // These programs can modify a named store directly.  Interpreters and
        // external services remain outside lexical inspection and are handled
        // by the documented command boundary.
        matches!(
            base,
            "rm" | "unlink"
                | "shred"
                | "truncate"
                | "dd"
                | "mv"
                | "cp"
                | "tee"
                | "rsync"
                | "install"
                | "ln"
                | "sqlite3"
        )
    };
    argv.iter().any(|t| names_store(t))
        && (argv.iter().any(|t| {
            destructive(t) || t.contains(" rm ") || t.contains(">") || t.starts_with("rm ")
        }) || deletion(argv))
}
pub(super) struct OutsideWait {
    pub dispatch_approval: Option<crate::native_workflow_dispatch::Previous>,
    pub started: Option<watch::Sender<Option<String>>>,
    pub wire_cancel: Option<cortex_engine::broker::CommandRequest>,
    pub rule: String,
    pub decider: String,
}
const OUTSIDE_DRAIN_GRACE: Duration = Duration::from_secs(2);

/// Where a worker's `command_run` stands against its wire call's launch budget.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ParkState {
    /// Still waiting for launch admission; the call has not answered.
    Queued,
    /// The initial intent exists, but the supervisor still needs final admission.
    Preparing,
    /// The call answered "queued, will run"; the command keeps its admission place.
    Parked,
    /// Admission cleared before the call parked it.
    Admitted,
}

/// The parking state of one worker command call (see [`park_queued`]).
pub(super) struct Park {
    request: cortex_engine::broker::CommandRequest,
    state: Mutex<ParkState>,
    /// The stop signal of the parked command's running entry; its admission wait
    /// observes it, so the owner (or the runtime) can stop a queued command.
    pub(super) cancel: watch::Sender<bool>,
    pub(super) origin: StopOrigin,
}

impl Park {
    pub(super) fn new(request: cortex_engine::broker::CommandRequest) -> Self {
        Self {
            request,
            state: Mutex::new(ParkState::Queued),
            cancel: watch::channel(false).0,
            origin: StopOrigin::default(),
        }
    }

    /// Launch admission cleared: whether the call already answered "queued". Waits for
    /// a parking in progress, so the queued receipt exists before the launch binds it.
    pub(super) async fn admitted(&self) -> CoreResult<bool> {
        let mut state = self.state.lock().await;
        let parked = *state == ParkState::Parked;
        *state = ParkState::Admitted;
        if *self.cancel.borrow() {
            return Err(CoreError::Refused(requested_stop(&self.origin).code()));
        }
        Ok(parked)
    }
}

pub(super) struct ParkContext {
    pub(super) park: Arc<Park>,
    pub(super) executor: Arc<StoreExecutor>,
    pub(super) credential: Credential,
    pub(super) running: Running,
    pub(super) identity: Identity,
    pub(super) key: String,
    pub(super) argv: Value,
    pub(super) hash: String,
    pub(super) reference: String,
    pub(super) suggest_wait: bool,
}

/// Record a command's launch intent (`intent` carries its `tool_call_ref`). For a
/// parked call the queued receipt already answered becomes the intent; a queued receipt
/// already settled (stopped, or recovered, while it waited) refuses the launch.
#[allow(clippy::too_many_arguments)]
fn write_intent_tx(
    db: &rusqlite::Connection,
    parked: bool,
    task: &str,
    key: &str,
    channel: &str,
    operation: &str,
    hash: &str,
    intent: &Value,
) -> CoreResult<()> {
    if !parked {
        db.execute(
            "INSERT INTO runtime_requests VALUES (?,?,?,?,?,?)",
            (task, key, channel, operation, hash, intent.to_string()),
        )?;
        return Ok(());
    }
    if db.execute(
        "UPDATE runtime_requests SET result_json=? WHERE task_id=? AND actor=? AND request_key=?
         AND operation=? AND digest=? AND json_extract(result_json,'$.tool_call_ref')=?
         AND json_extract(result_json,'$.launch_phase')='queued'
         AND json_extract(result_json,'$.settled') IS NOT 1",
        (
            intent.to_string(),
            task,
            channel,
            key,
            operation,
            hash,
            intent["tool_call_ref"].as_str(),
        ),
    )? != 1
    {
        return Err(CoreError::Refused("command_outcome_unknown"));
    }
    Ok(())
}

/// Why a parked command has not started yet and what the worker does with it.
const QUEUED_MESSAGE: &str = "This command is queued for launch admission (host memory or launch contention) and will run when admitted; nothing has run yet and no retry is needed. Its receipt comes under this tool_call_ref.";

/// Runs a worker's `command_run` launch (`launch`: admission, then the supervised
/// start) and answers its call. When the launch is still queued for admission
/// [`cortex_engine::broker::COMMAND_PARK_MARGIN`] before the call's launch budget runs
/// out, the call answers `state: queued` with the command's `tool_call_ref` instead of
/// failing with `command_request_expired_before_start`: the request is parked (it keeps
/// waiting with memory waits excluded from the admission bound), a queued receipt and
/// `NATIVE_COMMAND_QUEUED` are recorded, and the command is a running entry, so
/// `command_wait` and the end-of-turn continuation (`NATIVE_COMMAND_PENDING_REPLY`)
/// deliver its settled receipt. A parked launch that never starts settles its receipt
/// as `command_not_started` with the cause.
pub(super) async fn park_queued<F>(context: ParkContext, launch: F) -> CoreResult<Value>
where
    F: std::future::Future<Output = CoreResult<Value>> + Send + 'static,
{
    let ParkContext {
        park,
        executor,
        credential,
        running,
        identity,
        key,
        argv,
        hash,
        reference,
        suggest_wait: wait_supported,
    } = context;
    // The launch keeps its wire request (a host reroute reads it) on its own task.
    let launch = cortex_engine::broker::with_command_request(park.request.clone(), launch);
    #[cfg(test)]
    let launch = crate::native_resources::carry_fixtures(launch);
    let mut job = tokio::spawn(launch);
    let remaining = park.request.remaining();
    if remaining <= cortex_engine::broker::COMMAND_PARK_MARGIN {
        // Preparation may have consumed the margin. Keep ordinary short
        // requests bounded, but park promptly on an observed memory wait.
        tokio::select! {
            joined = &mut job => return joined.map_err(|_| CoreError::Refused("command_outcome_unknown"))?,
            _ = park.request.wait_for_memory_observation() => {}
        }
    } else {
        tokio::select! {
            joined = &mut job => return joined.map_err(|_| CoreError::Refused("command_outcome_unknown"))?,
            _ = tokio::time::sleep(remaining - cortex_engine::broker::COMMAND_PARK_MARGIN) => {}
        }
    }
    let bound = crate::native_resources::command_admission_bound();
    let mut state = park.state.lock().await;
    let preparing = *state == ParkState::Preparing;
    if !(preparing || *state == ParkState::Queued) || !park.request.park(bound) {
        // Admission already cleared (the launch answers as before), or the request was
        // already cancelled or expired (the launch refuses itself).
        drop(state);
        return job
            .await
            .map_err(|_| CoreError::Refused("command_outcome_unknown"))?;
    }
    let flight = (!preparing).then(|| Flight::new(&reference));
    let (done, finished) = watch::channel(false);
    running.lock().await.insert(
        reference.clone(),
        crate::native_owner_controls::RunningCommand {
            task: identity.task.clone(),
            channel: credential.channel_id.clone(),
            cancel: park.cancel.clone(),
            done: finished.clone(),
            origin: park.origin.clone(),
        },
    );
    let (c, i, k, r) = (
        credential.clone(),
        identity.clone(),
        key.clone(),
        reference.clone(),
    );
    let written = match executor.write(move |db| {
        if channels::authenticate(db, &c.channel_id, c.secret(), true)? != i {
            return Err(CoreError::Refused("channel_or_access_changed"));
        }
        if preparing {
            // The first gate already wrote the intent. Only the exact unlaunched
            // command can become queued at the second gate.
            if db.execute(
                "UPDATE runtime_requests SET result_json=json_set(result_json,'$.launch_phase','queued')
                 WHERE task_id=? AND actor=? AND request_key=? AND operation='command_run'
                 AND digest=? AND json_extract(result_json,'$.tool_call_ref')=?
                 AND json_extract(result_json,'$.handle') IS NULL
                 AND json_extract(result_json,'$.settled') IS NOT 1",
                (&i.task, &c.channel_id, &k, &hash, &r),
            )? != 1 {
                return Err(CoreError::Refused("command_outcome_unknown"));
            }
        } else {
            db.execute(
                "INSERT INTO runtime_requests VALUES (?,?,?,'command_run',?,?)",
                (
                    &i.task,
                    &k,
                    &c.channel_id,
                    &hash,
                    json!({"complete":false,"tool_call_ref":r,"argv":argv,"launch_phase":"queued"})
                        .to_string(),
                ),
            )?;
        }
        lifecycle::event_tx(
            db,
            &i.task,
            "NATIVE_COMMAND_QUEUED",
            json!({"ref":r,"channel_id":c.channel_id,"attempt":i.attempt,"request_key":k,
                "reason":"launch_admission","admission_bound_ms":bound.as_millis() as u64}),
        )?;
        // The end-of-turn continuation waits for this command and delivers its receipt.
        lifecycle::event_tx(
            db,
            &i.task,
            "NATIVE_COMMAND_PENDING_REPLY",
            json!({"ref":r,"channel_id":c.channel_id,"attempt":i.attempt}),
        )?;
        Ok(())
    }) {
        Ok(reply) => recv(reply).await,
        Err(error) => Err(error),
    };
    if let Err(error) = written {
        // Nothing answered "queued": stop the queued launch before it binds anything.
        park.cancel.send_replace(true);
        job.abort();
        let mut entries = running.lock().await;
        if entries
            .get(&reference)
            .is_some_and(|entry| entry.done.same_channel(&finished))
        {
            entries.remove(&reference);
        }
        return Err(error);
    }
    *state = ParkState::Parked;
    drop(state);
    let (task, actor) = (identity.task.clone(), credential.channel_id.clone());
    let finish_reference = reference.clone();
    tokio::spawn(async move {
        let _flight = flight;
        let reference = finish_reference;
        let outcome = match job.await {
            Ok(result) => result,
            Err(_) => Err(CoreError::Refused("command_outcome_unknown")),
        };
        if let Err(error) = &outcome {
            // A launch that never bound a supervisor never released its payload.
            let cause = error.code().to_owned();
            let (t, a, k, r) = (task.clone(), actor.clone(), key.clone(), reference.clone());
            if let Ok(reply) = executor.write(move |db| {
                let raw: Option<String> = db
                    .query_row(
                        "SELECT result_json FROM runtime_requests WHERE task_id=? AND actor=? AND request_key=?
                         AND operation='command_run'",
                        (&t, &a, &k),
                        |row| row.get(0),
                    )
                    .optional()?;
                let receipt: Value = serde_json::from_str(raw.as_deref().unwrap_or("null"))?;
                if receipt["handle"].is_object() || receipt["tool_call_ref"] != r.as_str() {
                    return Ok(false);
                }
                settle_unrecorded_tx(
                    db,
                    &t,
                    &a,
                    &k,
                    Some(&r),
                    "command_not_started",
                    None,
                    "payload_never_released",
                    Some(&cause),
                    &Value::Null,
                )
            }) {
                let _ = recv(reply).await;
            }
        }
        // A launched command's own monitor replaced the queued entry: wait for it.
        let monitor = running
            .lock()
            .await
            .get(&reference)
            .filter(|entry| !entry.done.same_channel(&finished))
            .map(|entry| entry.done.clone());
        if let Some(mut monitor) = monitor {
            let _ = monitor.wait_for(|settled| *settled).await;
        }
        done.send_replace(true);
        let mut entries = running.lock().await;
        if entries
            .get(&reference)
            .is_some_and(|entry| entry.done.same_channel(&finished))
        {
            entries.remove(&reference);
        }
    });
    let mut reply = json!({"state":"queued","tool_call_ref":reference,"complete":false,
        "settled":false,"launched":false,"queued_for":"launch_admission"});
    if wait_supported {
        suggest_wait(&mut reply, &reference)?;
        let next = reply["message"].as_str().unwrap_or_default().to_owned();
        reply["message"] = json!(format!("{QUEUED_MESSAGE} {next}"));
    } else {
        reply["message"] = json!(format!(
            "{QUEUED_MESSAGE} End the turn when no other work remains; Cortex resumes this assignment with the receipt."
        ));
    }
    Ok(crate::native_sources::reply(reply))
}
const OUTSIDE_KILL_DRAIN_GRACE: Duration = Duration::from_secs(1);

pub(super) fn suggest_wait(value: &mut Value, reference: &str) -> CoreResult<()> {
    let reference = CommandReference::parse(reference)
        .ok_or(CoreError::Refused("invalid_command_handle"))?
        .as_str();
    value["tool_call_ref"] = json!(reference);
    value["wait_supported"] = json!(true);
    value["next_action"] = json!("command_wait");
    value["message"] = json!(format!(
        "Call command_wait with tool_call_ref {reference} and a fresh request_key for the wait. Reuse that wait key only when retrying the identical wait. End the turn if the reply is waiting. Cortex will resume this assignment with the observed outcome."
    ));
    Ok(())
}

/// A runtime-generated receipt identity. Parse only from a bound receipt,
/// never from stdout, stderr, an engine update or a redaction placeholder.
struct CommandReference<'a>(&'a str);

impl<'a> CommandReference<'a> {
    fn parse(value: &'a str) -> Option<Self> {
        let suffix = value.strip_prefix("native-command:")?;
        let hex = |part: &str| {
            part.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        };
        let valid = match suffix.split_once('-') {
            Some((first, second)) => {
                first.len() == 12 && second.len() == 12 && hex(first) && hex(second)
            }
            None => suffix.len() == 24 && hex(suffix),
        };
        valid.then_some(Self(value))
    }

    fn as_str(&self) -> &'a str {
        self.0
    }
}

fn new_command_reference() -> CoreResult<String> {
    let id = crate::native_effects::identity()?;
    Ok(format!("native-command:{}-{}", &id[..12], &id[12..24]))
}

/// Observe exit without reaping the group leader. While its PID is still
/// owned, cleanup cannot accidentally address a recycled process group.
async fn outside_group_exited(pid: u32) -> std::io::Result<()> {
    fn exited(pid: u32) -> std::io::Result<bool> {
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                pid,
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if result != 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                return Ok(false);
            }
            return Err(error);
        }
        Ok(unsafe { info.assume_init().si_pid() } != 0)
    }
    while !exited(pid)? {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

pub(super) async fn outside_capture(
    executor: Arc<StoreExecutor>,
    credential: Credential,
    running: Running,
    root: PathBuf,
    args: &Value,
    confirmed_mode: &str,
    (mut cancel, stop_origin): (watch::Receiver<bool>, StopOrigin),
    rerouted: Option<Value>,
    writing_assignment: bool,
    waiting: OutsideWait,
    launched: &mut bool,
) -> CoreResult<Value> {
    let wait_supported = waiting.started.is_some();
    let confirmed_mode_auto = confirmed_mode == "auto";
    let c = credential.clone();
    let cwd = root.clone();
    let (identity, dir, project_root, worker, goal, checkout) =
        recv(executor.publication(move |store| {
            let i = store.read(|db| channels::authenticate(db, &c.channel_id, c.secret(), true))?;
            if writing_assignment && !confirmed_mode_auto {
                store.write(|db| writable(db, &i, None))?;
            }
            let goal: Option<String> = store.read(|db| {
                Ok(db
                    .query_row(
                        "SELECT goal FROM runtime_tasks WHERE task_id=?",
                        [&i.task],
                        |r| r.get(0),
                    )
                    .optional()?)
            })?;
            let worker = i.profile.clone().unwrap_or_else(|| i.role.clone());
            let checkout = if i.assignment.is_some() {
                crate::native_project::checkout_binding(store, &i)?.filter(|binding| {
                    binding["root"]
                        .as_str()
                        .is_some_and(|checkout_root| cwd.starts_with(checkout_root))
                })
            } else {
                None
            };
            let dir = store.key().directory().join(&i.task).join(".native-output");
            cortex_core::store::locks::private_directory(
                &store.key().directory().join(&i.task),
                true,
            )?;
            cortex_core::store::locks::private_directory(&dir, true)?;
            Ok((
                i,
                dir,
                store.key().checkout_root().to_path_buf(),
                worker,
                goal,
                checkout,
            ))
        })?)
        .await?;
    let observation_root = checkout
        .as_ref()
        .and_then(|binding| binding["root"].as_str())
        .map_or_else(|| project_root.clone(), PathBuf::from);
    let argv: Vec<String> = serde_json::from_value(args["argv"].clone())?;

    let secret_file = crate::native_command_credential::request(&argv)?
        .map(|id| crate::native_command_credential::open(&project_root, &root, id))
        .transpose()?;
    if !confirmed_mode_auto && seals_live_store(&argv) {
        return Err(CoreError::Refused("cortex_live_store"));
    }
    let task = identity.task.clone();
    let fence = crate::native_resources::CommandFence::capture(
        &executor,
        &credential,
        &identity,
        confirmed_mode,
    )
    .await?;
    let substantial =
        crate::native_resources::Work::command(&argv) != crate::native_resources::Work::Light;
    let placement =
        crate::native_command_scope::Placement::for_outside(secret_file.is_some(), substantial)
            .await?;
    crate::native_resources::command_channel(
        &executor,
        &identity,
        &argv,
        &placement,
        None,
        waiting.wire_cancel.clone(),
        Some((cancel.clone(), stop_origin.clone())),
        || fence.check(&executor, &credential),
    )
    .await?;
    if *cancel.borrow() {
        return Err(CoreError::Refused(requested_stop(&stop_origin).code()));
    }
    let reference = new_command_reference()?;
    let id = format!("lo_{}", &crate::native_effects::identity()?[..12]);
    let filename = format!("{id}.bin");
    let late_id = format!("{id}-late");
    let late_filename = format!("{late_id}.bin");
    let (_, mut output_path) = UncommittedOutput::create(&dir, &filename)?;
    let (_, mut late_path) = UncommittedOutput::create(&dir, &late_filename)?;
    let (t, r, a, actor) = (
        task.clone(),
        reference.clone(),
        argv.clone(),
        credential.channel_id.clone(),
    );
    let key = args["request_key"]
        .as_str()
        .ok_or(CoreError::Refused("invalid_request"))?
        .to_owned();
    let (intent_key, mode, c) = (key.clone(), confirmed_mode.to_owned(), credential.clone());
    let _flight = Flight::new(&reference);
    let assignment = identity.assignment.clone();
    let bind_work = root.starts_with(&observation_root)
        && lifecycle::completion::observes_check_revision(&argv);
    let dispatch_args = args["argv"].clone();
    let dispatch_approval = waiting.dispatch_approval.clone();
    let initial_fence = fence.clone();
    let work_set = recv(executor.write(move |db| {
        initial_fence.check_tx(db, &c)?;
        if let Some(assignment) = assignment.as_deref() {
            waits::check_mutation_tx(db, &t, assignment)?;
        }
        crate::native_access::still_confirmed(db, &c, &mode)?;
        crate::native_workflow_dispatch::require_current(db, &t, &dispatch_args, dispatch_approval.as_ref())?;
        let bound = db.execute("UPDATE runtime_requests SET result_json=json_set(result_json,
              '$.tool_call_ref',?,'$.argv',json(?),'$.wait_supported',json(?),
              '$.launch_protocol',?,'$.launch_phase','preparing')
            WHERE task_id=? AND actor=? AND request_key=? AND operation='outside_command'
            AND json_extract(result_json,'$.complete')=0 AND json_extract(result_json,'$.settled') IS NOT 1",
            (&r,serde_json::to_string(&a)?,wait_supported.to_string(),OUTSIDE_LAUNCH_PROTOCOL,&t,&actor,&intent_key))?;
        if bound != 1 {
            return Err(CoreError::Refused("command_outcome_unknown"));
        }
        lifecycle::event_tx(db, &t, "NATIVE_COMMAND_STARTED", json!({"ref":r,"argv":a,"channel_id":actor}))?;
        crate::owner_command_output::coordinator_marker(db, &t, &actor, &r, "in_progress")?;
        let Some(assignment) = assignment.filter(|_| bind_work) else { return Ok(None); };
        let raw: Option<String> = db.query_row("SELECT scope_json FROM runtime_nodes WHERE task_id=? AND assignment_ref=?",
            (&t, &assignment), |r| r.get(0)).optional()?;
        let Some(raw) = raw else { return Ok(None); };
        let scopes = policy::effective_scope_tx(db, &t, Some(&assignment), &raw)?;
        Ok(lifecycle::worker_checks::work_set_tx(db, &t, Some(&assignment), &scopes)?
            .map(|paths| (assignment, paths)))
    })?).await?;
    // Shared files of a proposal scope stay proposal-only: capture them so a write by
    // this command is reverted and reported after the process ended.
    let shared_capture = match identity.assignment.clone() {
        Some(assignment) => {
            let (t, scope_root) = (task.clone(), observation_root.clone());
            let paths = recv(executor.write(move |db| {
                Ok(policy::proposal_scope(db, &t, &assignment)?
                    .into_iter()
                    .map(|file| file.path)
                    .collect::<Vec<_>>())
            })?)
            .await?;
            crate::native_shared_guard::Capture::take(&scope_root, &paths)
        }
        None => None,
    };
    let launch = crate::native_change_set::Launch::default();
    let before = {
        let (r, a) = (observation_root.clone(), argv.clone());
        crate::native_change_set::Before::start(
            launch.clone(),
            observation_root.clone(),
            async move { check_digest(r, &a).await },
            true,
        )
    };
    // Every host command, in every access mode, works in a private scratch directory
    // below the project's own `.tmp`, with TMPDIR and the tool-specific temp variables
    // pointing at it: the runtime never leaves a command's temporary files in the
    // system /tmp. A project folder that cannot hold it fails closed before launch.
    let scratch = match cortex_core::project_tmp::ensure(&project_root) {
        Ok(parent) => Some(parent),
        Err(_) => {
            let (t, a, k, r) = (task, credential.channel_id, key, reference);
            return recv(executor.write(move |db| {
                    settle_unrecorded_tx(db, &t, &a, &k, Some(&r), "command_not_started", None,
                        "payload_never_released", Some("scratch_create_failed"), &Value::Null)?;
                    let raw: String = db.query_row("SELECT result_json FROM runtime_requests WHERE task_id=? AND actor=? AND request_key=?",
                        (&t, &a, &k), |row| row.get(0))?;
                    let receipt: Value = serde_json::from_str(&raw)?;
                    Ok(receipt["reply"]["structuredContent"].clone())
                })?).await;
        }
    };
    // A command in an isolated copy reuses the base checkout's dependency output and the
    // shared download caches; seeding is best effort and never blocks the command.
    let build_env = {
        let (base, copy) = (project_root.clone(), observation_root.clone());
        tokio::task::spawn_blocking(move || crate::native_build_cache::prepare(&base, &copy))
            .await
            .unwrap_or_default()
    };
    let askpass = crate::native_askpass::Channel::open(crate::native_askpass::Meta {
        task: task.clone(),
        task_title: goal,
        worker,
        project_root: project_root.clone(),
        argv: argv.clone(),
        cwd: root.clone(),
    })
    .ok();
    let launch_argv = if askpass.is_some() {
        crate::native_askpass::with_askpass(&argv)
    } else {
        argv.clone()
    };
    let status_file = format!("{id}.status");
    let stop_file = format!("{id}.stop");
    let spec = crate::native_command_supervisor::Spec {
        root: observation_root.clone(),
        cwd: root.clone(),
        argv: launch_argv,
        profile: "outside_confirmed".to_owned(),
        auto: confirmed_mode_auto,
        checkout: checkout.clone(),
        writes: Vec::new(),
        protected: Vec::new(),
        secrets: None,
        output: dir.join(&filename),
        status: dir.join(&status_file),
        stop: dir.join(&stop_file),
        reference: reference.clone(),
        timeout: args["timeout_seconds"].as_u64().unwrap_or(600),
        launch_deadline_ns: waiting
            .wire_cancel
            .as_ref()
            .map(cortex_engine::broker::CommandRequest::deadline),
        outside: Some(crate::native_command_supervisor::OutsideSpec {
            work_set: work_set.as_ref().map(|(_, paths)| paths.clone()),
            wait_supported,
            late: dir.join(&late_filename),
            scratch,
            build_env,
        }),
    };
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let executable = std::env::current_exe()?;
    let mut command = Command::from(placement.launcher(&executable));
    command
        .arg(crate::native_command_supervisor::MODE)
        .env_remove("CORTEX_CHANNEL_SECRET")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
    let tool_path = crate::tool_path::for_commands()
        .filter(|path| !path.is_empty())
        .unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".into());
    if let Some(channel) = &askpass {
        command.envs(channel.env(&tool_path));
    } else {
        command.env("PATH", tool_path);
    }
    if let Some(socket) = host_ssh_agent() {
        command.env("SSH_AUTH_SOCK", socket);
    }
    command.env_remove(crate::native_command_credential::FD_ENV);
    if let Some(file) = secret_file {
        crate::native_command_credential::attach(&mut command, file);
    }
    crate::native_resources::check_wire_launch(waiting.wire_cancel.as_ref())?;
    if *cancel.borrow() {
        return Err(CoreError::Refused(requested_stop(&stop_origin).code()));
    }
    let mut child = command.spawn()?;
    let mut input = child
        .stdin
        .take()
        .ok_or(CoreError::Refused("invalid_command_supervisor"))?;
    input.write_all(&serde_json::to_vec(&spec)?).await?;
    input.write_all(b"\n").await?;
    let mut messages = tokio::io::BufReader::new(
        child
            .stdout
            .take()
            .ok_or(CoreError::Refused("invalid_command_supervisor"))?,
    )
    .lines();
    let message = tokio::time::timeout(Duration::from_secs(60), messages.next_line())
        .await
        .map_err(|_| CoreError::Refused("outside_command_prepare_timeout"))??
        .ok_or(CoreError::Refused("invalid_command_supervisor"))?;
    let message: Value = serde_json::from_str(&message)?;
    let pid = child
        .id()
        .ok_or(CoreError::Refused("command_identity_unavailable"))?;
    if crate::native_command_supervisor::identity(pid).as_ref() != Some(&message["ready"]) {
        return Err(CoreError::Refused("command_handle_identity_mismatch"));
    }
    #[cfg(feature = "test-observations")]
    crate::native_outside_test_gate::before_registration(&argv, pid).await?;
    let mut outside_phases = serde_json::Map::new();
    let admission_started = std::time::Instant::now();
    let mut permit = crate::native_resources::command_channel(
        &executor,
        &identity,
        &argv,
        &placement,
        Some(pid),
        waiting.wire_cancel.clone(),
        Some((cancel.clone(), stop_origin.clone())),
        || fence.check(&executor, &credential),
    )
    .await?;
    outside_phases.insert(
        "admission_ms".into(),
        json!(admission_started.elapsed().as_millis() as u64),
    );
    let denials = {
        let t = task.clone();
        recv(executor.read(move |db| denials(db, &t))?).await?
    };
    let timeout_default = args["timeout_seconds"].is_null()
        || rerouted
            .as_ref()
            .is_some_and(|note| note["timeout_default"] == true);
    let mut handle = json!({"reference":reference,"identity":message["ready"],"status":status_file,
        "stop":stop_file,"output":filename,"id":id,"argv":argv,"cwd":root,"profile":"outside_confirmed",
        "mode":confirmed_mode,"denied":denials,"wait_supported":wait_supported,"late":late_filename,
        "work_set":work_set,
        "late_id":late_id,"rerouted":rerouted,"rule":waiting.rule,"decider":waiting.decider,
        "timeout_seconds":spec.timeout,"timeout_default":timeout_default});
    if let Some(binding) = checkout {
        handle["checkout"] = binding;
    }
    let (bound, c, t, k, mode) = (
        handle.clone(),
        credential.clone(),
        task.clone(),
        key.clone(),
        confirmed_mode.to_owned(),
    );
    let provider_action = identity.role == "outcome-provider";
    let provider_evidence = if provider_action {
        let (task, channel, key, argv) = (
            t.clone(),
            c.channel_id.clone(),
            k.clone(),
            bound["argv"].clone(),
        );
        let current = recv(executor.read(move |db| {
            lifecycle::outcome_readiness::launch_current(db, &task, &channel, &key, &argv)
        })?)
        .await?;
        if let Some((spec, binding)) = current {
            if crate::native_access::github_origin(&root).await? != spec.repository {
                return Err(CoreError::Refused("outcome_github_origin_unverified"));
            }
            let (snapshot, work_sets) =
                crate::native_access::readiness_inputs(&executor, &root, &t, &spec).await?;
            Some((spec, binding, snapshot, work_sets))
        } else {
            None
        }
    } else {
        None
    };
    let prompt_fence = fence.clone();
    recv(executor.publication(move |store| {
        if bound.get("checkout").is_some()
            && crate::native_project::checkout_binding(store, &identity)?.as_ref()
                != bound.get("checkout")
        {
            return Err(CoreError::Refused("worktree_binding_invalid"));
        }
        store.write(move |db| {
            fence.check_tx(db, &c)?;
            crate::native_access::still_confirmed(db, &c, &mode)?;
            if provider_action {
                let current = lifecycle::outcome_readiness::launch_current(db,&t,&c.channel_id,&k,&bound["argv"])?;
                if let Some((spec,binding,snapshot,work_sets)) = provider_evidence {
                    if current != Some((spec.clone(),binding.clone())) ||
                        lifecycle::outcome_readiness::status(db,&t,&spec.id,&snapshot,&work_sets)?["binding"] != binding {
                        return Err(CoreError::Refused("outcome_not_ready"));
                    }
                }
            }
            if db.execute("UPDATE runtime_requests SET result_json=json_set(result_json,'$.handle',json(?),'$.launch_phase','registered')
                 WHERE task_id=? AND actor=? AND request_key=? AND operation='outside_command'
                 AND json_extract(result_json,'$.tool_call_ref')=? AND json_extract(result_json,'$.launch_protocol')=?
                 AND json_extract(result_json,'$.launch_phase')='preparing' AND json_extract(result_json,'$.settled') IS NOT 1",
                (bound.to_string(), &t, &c.channel_id, &k, bound["reference"].as_str(), OUTSIDE_LAUNCH_PROTOCOL))? != 1 {
                return Err(CoreError::Refused("command_outcome_unknown"));
            }
            lifecycle::event_tx(db, &t, "NATIVE_COMMAND_PROCESS",
                json!({"ref":bound["reference"],"process_identity":bound["identity"],"supervised":true}))?;
            Ok(())
        })
    })?).await?;
    output_path.retain();
    late_path.retain();
    let (stop, mut stopped) = watch::channel(false);
    if let Some(channel) = &askpass {
        let (c, task, key, reference, mode) = (
            credential.clone(),
            task.clone(),
            key.clone(),
            reference.clone(),
            confirmed_mode.to_owned(),
        );
        channel.authorize_saved(executor.clone(), cancel.clone(), stopped.clone(), move |db| {
            prompt_fence.check_tx(db, &c)?;
            crate::native_access::still_confirmed_running(db, &c, &mode, Some(&reference))?;
            let live: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_requests WHERE task_id=? AND actor=? AND request_key=?
                 AND operation='outside_command' AND json_extract(result_json,'$.tool_call_ref')=?
                 AND json_extract(result_json,'$.launch_phase')='registered'
                 AND json_extract(result_json,'$.settled') IS NOT 1)",
                (&task, &c.channel_id, &key, &reference), |row| row.get(0),
            )?;
            if !live {
                return Err(CoreError::Refused("command_outcome_unknown"));
            }
            Ok(())
        });
    }
    let (done, finished) = watch::channel(false);
    running.lock().await.insert(
        reference.clone(),
        crate::native_owner_controls::RunningCommand {
            task: task.clone(),
            channel: credential.channel_id.clone(),
            cancel: stop,
            done: finished,
            origin: stop_origin.clone(),
        },
    );
    let result = async {
        if *cancel.borrow() || *stopped.borrow() {
            return Err(CoreError::Refused(requested_stop(&stop_origin).code()));
        }
        crate::native_resources::check_wire_launch(waiting.wire_cancel.as_ref())?;
        launch.released();
        input
            .write_all(
                crate::native_command_supervisor::release_message(waiting.wire_cancel.as_ref())
                    .as_bytes(),
            )
            .await?;
        permit.released();
        *launched = true;
        drop(input);
        let mut announced = false;
        let mut stop_sent = false;
        let process_started = std::time::Instant::now();
        let mut poll = Duration::from_millis(1);
        let mut status = loop {
            let status = crate::native_command_handles::observe(&dir, &handle)?;
            if status["state"] == "finished" {
                break status;
            }
            if !announced && status["launched"] == true {
                if let Some(started) = &waiting.started {
                    started.send_replace(Some(reference.clone()));
                }
                announced = true;
            }
            if !stop_sent && (*cancel.borrow() || *stopped.borrow()) {
                crate::native_command_handles::stop(&dir, &handle, requested_stop(&stop_origin))?;
                stop_sent = true;
            }
            // Back off from 1 ms so a trivial command is noticed at once.
            tokio::select! {
                _ = tokio::time::sleep(poll) => {},
                _ = cancel.changed() => {},
                _ = stopped.changed() => {},
            }
            poll = (poll * 2).min(Duration::from_millis(25));
        };
        if let Some(channel) = &askpass {
            channel.close();
        }
        outside_phases.insert(
            "process_wait_ms".into(),
            json!(process_started.elapsed().as_millis() as u64),
        );
        let shared_write = shared_capture.as_ref().and_then(|capture| capture.settle());
        let observed = before.finish().await;
        let listing_started = std::time::Instant::now();
        let (revision, mut changes) = if status["launched"] == true {
            let (after, snapshot) = tokio::join!(
                check_digest(observation_root.clone(), &argv),
                crate::native_change_set::snapshot(observation_root.clone())
            );
            let listed = observed.listing.unwrap_or(Err("listing_failed"));
            (
                after.filter(|digest| observed.digest.as_ref() == Some(digest)),
                crate::native_change_set::record_with(
                    &listed,
                    &snapshot,
                    observed.touched.as_ref(),
                ),
            )
        } else {
            (None, crate::native_change_set::unchanged("not_launched"))
        };
        crate::native_change_set::add(&mut changes, &observed.meta);
        if let Some(record) = &shared_write {
            crate::native_change_set::add(&mut changes, record);
        }
        outside_phases.insert(
            "change_listing_ms".into(),
            json!(listing_started.elapsed().as_millis() as u64),
        );
        status["phase_ms"] = Value::Object(outside_phases);
        let prompts = askpass
            .as_ref()
            .map(|channel| channel.outcomes())
            .unwrap_or_default();
        if !prompts.is_empty() {
            status["sudo_prompts"] = json!(prompts);
        }
        let (actor, t) = (credential.channel_id, task);
        recv(executor.publication(move |store| {
            crate::native_command_handles::settle(
                store,
                &t,
                &actor,
                &key,
                &handle,
                &status,
                revision,
                Some(changes),
                None,
            )
        })?)
        .await
    }
    .await;
    if *launched {
        let _ = tokio::time::timeout(OUTSIDE_KILL_DRAIN_GRACE, child.wait()).await;
    }
    done.send_replace(true);
    running.lock().await.remove(&reference);
    result
}

// Keep the gate descriptor valid through fork. Cancellation must still wake
// the child while the spawning thread retains its reference to that descriptor.
struct PayloadGate(Arc<UnixStream>);
impl AsRawFd for PayloadGate {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}
impl Drop for PayloadGate {
    fn drop(&mut self) {
        let _ = self.0.shutdown(std::net::Shutdown::Both);
    }
}

fn gate_io(fd: RawFd, mut bytes: &mut [u8], send: bool) -> std::io::Result<()> {
    while !bytes.is_empty() {
        let count = unsafe {
            if send {
                libc::send(fd, bytes.as_ptr().cast(), bytes.len(), libc::MSG_NOSIGNAL)
            } else {
                libc::read(fd, bytes.as_mut_ptr().cast(), bytes.len())
            }
        };
        if count == 0 {
            return Err(std::io::Error::from_raw_os_error(libc::ECANCELED));
        }
        if count < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        bytes = &mut bytes[count as usize..];
    }
    Ok(())
}

struct OutsideChild(Option<std::process::Child>);
impl OutsideChild {
    fn wait(mut self) -> std::io::Result<std::process::ExitStatus> {
        let result = self.0.as_mut().unwrap().wait();
        if result.is_ok() {
            self.0.take();
        }
        result
    }
}
impl Drop for OutsideChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = tokio::task::spawn_blocking(move || child.wait());
        }
    }
}

fn gated_payload(
    mut cmd: std::process::Command,
    launch_deadline_ns: Option<u64>,
) -> std::io::Result<(
    tokio::io::unix::AsyncFd<PayloadGate>,
    tokio::task::JoinHandle<std::io::Result<OutsideChild>>,
)> {
    let (parent, child) = UnixStream::pair()?;
    parent.set_nonblocking(true)?;
    let parent = Arc::new(parent);
    // The Arc owns a stable descriptor. Only the forked child closes its own
    // inherited descriptor. Dropping the gate shuts down the connection
    // without closing the descriptor before Tokio deregisters it.
    let gate = unsafe { tokio::io::unix::AsyncFd::register(PayloadGate(parent.clone())) }
        .map_err(|error| error.into_parts().1)?;
    let supervisor = std::process::id() as libc::pid_t;
    // Rust waits for exec or its error before returning the child. Run fork/exec
    // off the async lane so the supervisor can publish the process group first.
    unsafe {
        cmd.pre_exec(move || {
            libc::close(parent.as_raw_fd());
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() != supervisor {
                return Err(std::io::Error::from_raw_os_error(libc::ECANCELED));
            }
            let fd = child.as_raw_fd();
            gate_io(fd, &mut libc::getpid().to_ne_bytes(), true)?;
            let mut release = [0];
            gate_io(fd, &mut release, false)?;
            if release != [b'g'] {
                return Err(std::io::Error::from_raw_os_error(libc::ECANCELED));
            }
            if libc::prctl(libc::PR_SET_PDEATHSIG, 0, 0, 0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            crate::native_command_supervisor::check_launch_deadline(launch_deadline_ns)
        });
    }
    Ok((
        gate,
        tokio::task::spawn_blocking(move || cmd.spawn().map(|child| OutsideChild(Some(child)))),
    ))
}

async fn payload_pid(gate: &tokio::io::unix::AsyncFd<PayloadGate>) -> std::io::Result<u32> {
    let mut bytes = [0; std::mem::size_of::<libc::pid_t>()];
    let mut offset = 0;
    while offset < bytes.len() {
        let count = gate
            .async_io(tokio::io::Interest::READABLE, |socket| {
                (&*socket.0).read(&mut bytes[offset..])
            })
            .await?;
        if count == 0 {
            return Err(std::io::Error::from_raw_os_error(libc::ECANCELED));
        }
        offset += count;
    }
    u32::try_from(libc::pid_t::from_ne_bytes(bytes))
        .map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))
}

pub(super) fn supervise_outside(
    spec: &crate::native_command_supervisor::Spec,
    outside: &crate::native_command_supervisor::OutsideSpec,
    input: &mut impl std::io::BufRead,
) -> std::io::Result<()> {
    use crate::native_command_supervisor as supervisor;
    let owner = supervisor::identity(std::process::id())
        .ok_or_else(|| std::io::Error::other("command_identity_unavailable"))?;
    let scratch = outside
        .scratch
        .as_deref()
        .map(ScratchDir::create)
        .transpose();
    let open = |path| {
        cortex_core::store::locks::open_private(path, false, false)
            .map_err(|_| std::io::Error::other("command_handle_file_invalid"))
    };
    let primary = open(&spec.output)?;
    let late = open(&outside.late)?;
    supervisor::publish(
        &spec.status,
        &json!({"ref":spec.reference,"supervisor":owner,"state":"ready"}),
    )?;
    let mut status = match supervisor::release_handshake(input, json!({"ready":owner}), spec.launch_deadline_ns) {
        Err(_) => json!({"launched":false,"failure":"command_not_started","cause":"call_ended_before_release",
            "output_complete":false}),
        Ok(_) if scratch.is_err() => json!({"launched":false,"failure":"command_not_started",
            "cause":"scratch_create_failed","output_complete":false}),
        Ok(deadline) => tokio::runtime::Builder::new_current_thread().enable_all().build()?
            .block_on(async {
                let not_started = |cause: &str| json!({"launched":false,"failure":"command_not_started",
                        "cause":cause,"output_complete":false});
                let stop = || supervisor::stop_reason(&spec.stop, &spec.reference, &owner);
                if let Some(reason) = stop() {
                    return Ok(not_started(reason.code()));
                }
                let work_start = outside.work_set.as_ref().and_then(|paths|
                    crate::native_work_set::digest(&spec.root, paths));
                let program = spec.argv.first().ok_or_else(|| std::io::Error::other("invalid_outside_command"))?;
                let reference = crate::native_command_credential::request(&spec.argv)
                    .map_err(|_| std::io::Error::other("invalid_command_credential"))?;
                let mut cmd = if reference.is_some() {
                    crate::native_command_credential::payload(&spec.argv[1])?
                } else {
                    let mut cmd = std::process::Command::new(program);
                    cmd.args(&spec.argv[1..]).stdin(Stdio::null());
                    cmd
                };
                cmd.current_dir(&spec.cwd).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);
                let checkout = spec.checkout.as_ref().and_then(|binding| binding["root"].as_str())
                    .map(std::path::Path::new).filter(|root| spec.cwd.starts_with(root));
                crate::native_command_sandbox::set_compose_scope(&mut cmd, checkout);
                if let Ok(Some(scratch)) = &scratch {
                    cmd.env("CORTEX_COMMAND_TMPDIR", &scratch.0);
                    for (name, value) in cortex_core::project_tmp::variables(&scratch.0) {
                        cmd.env(name, value);
                    }
                }
                for (name, value) in &outside.build_env {
                    cmd.env(name, value);
                }
                let (gate, mut spawned) = gated_payload(cmd, deadline)?;
                let pid = tokio::select! {
                    pid = payload_pid(&gate) => match pid {
                        Ok(pid) => pid,
                        Err(_) => return Ok(not_started("spawn_failed")),
                    },
                    _ = &mut spawned => return Ok(not_started("spawn_failed")),
                };
                let mut group = Group(Some(pid));
                let identity = supervisor::identity(pid)
                    .ok_or_else(|| std::io::Error::other("command_identity_unavailable"))?;
                supervisor::publish(&spec.status, &json!({"ref":spec.reference,"supervisor":owner,
                    "state":"ready","group":pid,"payload":identity}))?;
                if let Some(reason) = stop() {
                    return Ok(not_started(reason.code()));
                }
                gate.async_io(tokio::io::Interest::WRITABLE, |socket| {
                    gate_io(socket.as_raw_fd(), &mut [b'g'], true)
                }).await?;
                let mut child = match spawned.await {
                    Ok(Ok(child)) => child,
                    Ok(Err(error)) => {
                        // Failed exec was already reaped by std::process.
                        group.0.take();
                        if error.raw_os_error() == Some(libc::ETIME) {
                            return Ok(not_started("command_request_expired_before_start"));
                        }
                        let cause = match error.kind() {
                            std::io::ErrorKind::NotFound => "executable_or_interpreter_not_found",
                            std::io::ErrorKind::PermissionDenied => "exec_permission_denied",
                            _ => "spawn_failed",
                        };
                        return Ok(not_started(cause));
                    }
                    Err(_) => return Err(std::io::Error::other("outside_command_gate_failed")),
                };
                drop(gate);
                supervisor::publish(&spec.status, &json!({"ref":spec.reference,"supervisor":owner,
                    "state":"ready","group":pid,"payload":identity,"launched":true}))?;
                let mut tree = ProcessTree::new(pid);
                let output = Arc::new(Mutex::new(Some(primary)));
                let late = Arc::new(LateCapture::new(late));
                let pipes = child.0.as_mut().unwrap();
                let stdout = tokio::process::ChildStdout::from_std(pipes.stdout.take().unwrap())?;
                let stderr = tokio::process::ChildStderr::from_std(pipes.stderr.take().unwrap())?;
                let capture = output.clone();
                let late_capture = late.clone();
                let drains = async move {
                    matches!(tokio::join!(
                        drain_outside(stdout, capture.clone(), late_capture.clone()),
                        drain_outside(stderr, capture, late_capture),
                    ), (Ok(()), Ok(())))
                };
                tokio::pin!(drains);
                let wait = tokio::time::timeout(Duration::from_secs(spec.timeout), outside_group_exited(pid));
                tokio::pin!(wait);
                let mut observe = tokio::time::interval(Duration::from_millis(25));
                let mut drained = None;
                let mut failure = loop {
                    tokio::select! {
                        result = &mut wait => break match result {
                            Ok(Ok(())) => None, Ok(Err(_)) => Some("wait_failed"), Err(_) => Some("timeout"),
                        },
                        _ = observe.tick() => {
                            tree.observe();
                            if let Some(reason) = stop() { break Some(reason.code()); }
                        },
                        complete = &mut drains, if drained.is_none() => drained = Some(complete),
                    }
                };
                if failure.is_some() {
                    tree.kill();
                }
                if outside.wait_supported || failure.is_some() {
                    group.kill();
                }
                let output_complete = match drained {
                    Some(complete) => complete,
                    None => match tokio::time::timeout(OUTSIDE_DRAIN_GRACE, &mut drains).await {
                        Ok(complete) => { drained = Some(complete); complete }
                        Err(_) => false,
                    },
                };
                let late_complete = if drained.is_none() {
                    output.lock().await.take();
                    tree.kill();
                    group.kill();
                    Some(tokio::time::timeout(OUTSIDE_KILL_DRAIN_GRACE, &mut drains).await.unwrap_or(false))
                } else {
                    None
                };
                if failure.is_some() || !output_complete {
                    tree.kill();
                }
                group.kill();
                let status = match tokio::time::timeout(OUTSIDE_KILL_DRAIN_GRACE, tokio::task::spawn_blocking(move || child.wait())).await {
                    Ok(Ok(Ok(status))) if failure.is_none() => Some(status),
                    Ok(Ok(Ok(_))) => None,
                    _ => { failure.get_or_insert("wait_failed"); None },
                };
                if !output_complete { failure.get_or_insert("output_incomplete"); }
                use std::os::unix::process::ExitStatusExt;
                let signal = status.and_then(|s| s.signal());
                if signal.is_some() && failure.is_none() { failure = Some("process_signalled"); }
                let mut outcome = json!({"launched":true,"exit_code":status.and_then(|s| s.code()),
                    "signal":signal,"failure":failure,"output_complete":output_complete});
                if let (Some(paths), Some(start)) = (&outside.work_set, work_start) {
                    if let Some(end) = crate::native_work_set::digest(&spec.root, paths) {
                        outcome["work_set_observation"] = json!([start, end]);
                    }
                }
                if let Some(complete) = late_complete {
                    late.file.lock().await.sync_all()?;
                    let (hash, count) = fingerprint(&mut open(&outside.late)?)
                        .map_err(|_| std::io::Error::other("command_output_unavailable"))?;
                    outcome["late"] = json!({"hash":hash,"byte_count":count,"complete":complete,
                        "truncated":late.truncated.load(Ordering::SeqCst)});
                }
                Ok::<_, std::io::Error>(outcome)
            })?,
    };
    let mut file = open(&spec.output)?;
    file.sync_all()?;
    let (hash, count) =
        fingerprint(&mut file).map_err(|_| std::io::Error::other("command_output_unavailable"))?;
    status["ref"] = json!(spec.reference);
    status["supervisor"] = owner;
    status["state"] = json!("finished");
    status["hash"] = json!(hash);
    status["byte_count"] = json!(count);
    supervisor::publish(&spec.status, &status)
}

#[cfg(test)]
mod output_tests {
    use super::{create_command_output, process_is_running, ProcessTree};
    use cortex_core::CoreError;
    use std::{path::Path, time::Duration};

    #[test]
    fn outside_stop_before_release_retains_reason_without_running_payload() {
        use super::{supervise_outside, ScratchDir, StopReason};
        use crate::native_command_supervisor::{identity, status, OutsideSpec, Spec};
        use serde_json::json;
        use std::io::Cursor;

        for reason in [StopReason::RuntimeStopped, StopReason::OwnerStopped] {
            let project = ScratchDir::create(&std::env::temp_dir()).unwrap();
            let root = &project.0;
            create_command_output(root, "output").unwrap();
            create_command_output(root, "late").unwrap();
            let outside = OutsideSpec {
                work_set: None,
                wait_supported: true,
                late: root.join("late"),
                scratch: None,
                build_env: Vec::new(),
            };
            let spec = Spec {
                root: root.clone(),
                cwd: root.clone(),
                argv: vec!["/usr/bin/touch".into(), "ran".into()],
                profile: "outside_confirmed".into(),
                auto: true,
                checkout: None,
                writes: vec![],
                protected: vec![],
                secrets: None,
                output: root.join("output"),
                status: root.join("status"),
                stop: root.join("stop"),
                reference: "native-command:prelaunch".into(),
                timeout: 10,
                launch_deadline_ns: None,
                outside: None,
            };
            let handle = json!({"stop":"stop","reference":spec.reference,
                "identity":identity(std::process::id()).unwrap()});
            crate::native_command_handles::stop(root, &handle, reason).unwrap();
            supervise_outside(&spec, &outside, &mut Cursor::new(b"go\n")).unwrap();
            let result = status(&spec.status).unwrap();
            assert_eq!(result["launched"], false);
            assert_eq!(result["failure"], "command_not_started");
            assert_eq!(result["cause"], reason.code());
            assert!(!root.join("ran").exists());
        }
    }

    #[test]
    fn outside_supervisor_records_complete_plain_file_set_across_payload() {
        use super::{supervise_outside, ScratchDir};
        use crate::native_command_supervisor::{OutsideSpec, Spec};
        use std::{fs, io::Cursor};
        let project = ScratchDir::create(&std::env::temp_dir()).unwrap();
        let root = &project.0;
        fs::write(root.join("input"), "original").unwrap();
        for (index, (script, files, stable)) in [
            ("printf x > sibling", vec!["input"], Some(true)),
            ("printf modified > input", vec!["input"], Some(false)),
            ("true", vec!["input", "missing"], None),
            ("true", vec!["input", "dir/**"], None),
        ]
        .into_iter()
        .enumerate()
        {
            let paths: Vec<String> = files.into_iter().map(String::from).collect();
            let outside = OutsideSpec {
                work_set: Some(paths.clone()),
                wait_supported: true,
                late: root.join(format!("late{index}")),
                scratch: None,
                build_env: Vec::new(),
            };
            let output = format!("output{index}");
            create_command_output(root, &output).unwrap();
            create_command_output(root, &format!("late{index}")).unwrap();
            let spec = Spec {
                root: root.clone(),
                cwd: root.clone(),
                argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
                profile: "outside_confirmed".into(),
                auto: true,
                checkout: None,
                writes: vec![],
                protected: vec![],
                secrets: None,
                output: root.join(output),
                status: root.join(format!("status{index}")),
                stop: root.join("stop"),
                reference: format!("cmd{index}"),
                timeout: 10,
                launch_deadline_ns: None,
                outside: None,
            };
            supervise_outside(&spec, &outside, &mut Cursor::new(b"go\n")).unwrap();
            let status: serde_json::Value =
                serde_json::from_slice(&fs::read(&spec.status).unwrap()).unwrap();
            assert_eq!(status["exit_code"], 0);
            let record = &status["work_set_observation"];
            if let Some(stable) = stable {
                assert_eq!(record[0] == record[1], stable);
                assert_eq!(
                    Some(record[1].as_str().unwrap().to_owned()),
                    crate::native_work_set::digest(root, &paths)
                );
            } else {
                assert!(record.is_null());
            }
        }
    }

    #[test]
    fn replacement_reads_only_its_recovered_command_output() {
        use super::{channels, read_output, verify_output, waits, File, ScratchDir, Store};
        use cortex_core::{
            channels::Principal,
            lifecycle::{domain, TaskMachine},
            ports::ProcessObservation,
            scheduler::retry::{retry_lost_tx, RetryObservation, RetryWindow},
            OpenMode, ProjectKey, StoreChannel,
        };
        use serde_json::json;
        use std::{io::Write, os::unix::fs::DirBuilderExt};

        let project = ScratchDir::create(&std::env::temp_dir()).unwrap();
        let store = Store::open(
            ProjectKey::new(&project.0, StoreChannel::Dev).unwrap(),
            OpenMode::Initialize,
        )
        .unwrap();
        let owner = TaskMachine::new(&store)
            .create("t", "recover output", "owner")
            .unwrap();
        let output = store.key().directory().join("t/.native-output");
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&output)
            .unwrap();
        let recover = |db: &rusqlite::Transaction<'_>,
                       old: &channels::Credential,
                       id: &str,
                       next: &str| {
            let identity = channels::authenticate(db, &old.channel_id, old.secret(), true)?;
            let session = identity.session.as_deref().unwrap();
            let assignment = identity.assignment.as_deref().unwrap();
            db.execute(
                "INSERT INTO runtime_requests VALUES ('t','run',?,'command_run','bound',?)",
                (
                    &old.channel_id,
                    json!({"tool_call_ref":id,"complete":false}).to_string(),
                ),
            )?;
            waits::request_command_tx(db, &identity, &old.channel_id, session, id, "wait")?;
            let other = format!("other-{id}");
            for id in [id, other.as_str()] {
                let filename = format!("{id}.bin");
                writeln!(
                    super::create_command_output(&output, &filename)?,
                    "{id} failed"
                )?;
                let fingerprints = crate::native_output_index::fingerprint(&mut File::open(
                    output.join(&filename),
                )?)?;
                db.execute(
                    "INSERT INTO large_outputs VALUES (?,'t',?,'terminal',?,?,?,0,1,NULL,NULL,'now')",
                    (id, &old.channel_id, &fingerprints.sha256, filename, fingerprints.size as i64),
                )?;
                fingerprints.persist(db, id)?;
            }
            db.execute(
                "UPDATE runtime_requests SET result_json=? WHERE task_id='t' AND actor=? AND request_key='run'",
                (json!({"tool_call_ref":id,"settled":true,"complete":true,
                    "exit_code":1,"large_output_id":id}).to_string(), &old.channel_id),
            )?;
            let mut wait = waits::current_tx(db, "t", assignment)?.unwrap();
            waits::refresh_command_tx(db, &mut wait, false)?;
            assert!(waits::claim_tx(db, "t", assignment, session)?.is_some());
            domain::owner_pause_tx(db, "t", &owner, &format!("pause-{id}"), false, 0)?;
            channels::revoke_tx(db, &old.channel_id)?;
            db.execute(
                "UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?",
                [&old.channel_id],
            )?;
            let version = domain::pause_version_tx(db, "t")?;
            assert_eq!(
                domain::owner_pause_tx(db, "t", &owner, &format!("resume-{id}"), true, version)?
                    ["state"],
                "EXECUTING"
            );
            retry_lost_tx(
                db,
                "t",
                &RetryObservation {
                    assignment,
                    attempt: Some(&identity.attempt),
                    process: ProcessObservation::ConfirmedExited,
                    now: 1.0,
                    window: RetryWindow::default(),
                },
            )?;
            db.execute(
                "UPDATE runtime_nodes SET status='running',assignment_ref=? WHERE node_id='node'",
                [next],
            )?;
            let replacement =
                channels::issue_tx(db, "t", &owner, Principal::Worker { assignment: next })?;
            channels::bind_session_tx(db, &replacement, &format!("{next}-session"))?;
            Ok(replacement)
        };
        let (replacement, sibling) = store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
            db.execute_batch(
                "INSERT INTO runtime_nodes VALUES ('t',1,'node','worker-backend-dev','Run','[]','[]','execution','running','old',NULL);
                 INSERT INTO runtime_nodes VALUES ('t',1,'sibling','worker-senior-consultant','Inspect','[]','[]','execution','running','sibling',NULL);",
            )?;
            let old = channels::issue_tx(db, "t", &owner, Principal::Worker { assignment:"old" })?;
            channels::bind_session_tx(db, &old, "old-session")?;
            let replacement = recover(db, &old, "first", "replacement")?;
            let sibling = channels::issue_tx(db, "t", &owner, Principal::Worker { assignment:"sibling" })?;
            channels::bind_session_tx(db, &sibling, "sibling-session")?;
            Ok((replacement, sibling))
        }).unwrap();
        let identity = |credential: &channels::Credential| {
            store
                .read(|db| {
                    channels::authenticate(db, &credential.channel_id, credential.secret(), true)
                })
                .unwrap()
        };
        let read = |credential: &channels::Credential, id| {
            read_output(
                &store,
                &identity(credential),
                credential,
                &json!({"large_output_id":id}),
                false,
            )
        };
        let page = read(&replacement, "first").unwrap();
        assert_eq!(page["structuredContent"]["chunk"], "first failed\n");
        assert_eq!(page["structuredContent"]["exit_status"]["exit_code"], 1);
        assert_eq!(page["structuredContent"]["integrity_verified"], true);
        assert_eq!(
            read(&replacement, "other-first").unwrap_err().code(),
            "unknown_large_output_ref"
        );
        assert_eq!(
            read(&sibling, "first").unwrap_err().code(),
            "unknown_large_output_ref"
        );
        let coordinator = store
            .write(|db| {
                db.execute(
                    "UPDATE runtime_tasks SET state='RECONCILING' WHERE task_id='t'",
                    [],
                )?;
                let c = channels::issue_tx(db, "t", &owner, Principal::Coordinator)?;
                channels::bind_session_tx(db, &c, "coordinator-session")?;
                Ok(c)
            })
            .unwrap();
        let publisher = cortex_core::store::documents::Publisher::new(&store);
        let draft = publisher
            .create_draft("t", "worker", "general", "report")
            .unwrap();
        let summary =
            "Check native-command:historical exited with code 1. Retained output ID: `first`.";
        let body = format!("{}\n\n{summary}", draft.markdown.lines().next().unwrap());
        publisher
            .write_draft("t", "worker", &draft.draft_id, &body)
            .unwrap();
        let published = publisher
            .publish(
                "t",
                "worker",
                &draft.draft_id,
                "report",
                cortex_core::store::documents::Publication {
                    title: "Command evidence",
                    summary,
                    author: "worker",
                    source_revision: 0,
                    artifacts: json!([]),
                },
            )
            .unwrap();
        for reader in [&coordinator, &sibling] {
            let (page, _) = crate::native_documents::read_tool(
                &store,
                reader,
                &identity(reader),
                "read_report",
                &json!({"report_id":published.report_id}),
            )
            .unwrap();
            assert!(page["markdown"].as_str().unwrap().contains(summary));
            assert!(page["command_citations"]
                .as_str()
                .unwrap()
                .contains("grant no access"));
            assert_eq!(
                read(reader, "first").unwrap_err().code(),
                "unknown_large_output_ref"
            );
            if reader.channel_id == coordinator.channel_id {
                store
                    .write(|db| {
                        db.execute(
                            "UPDATE runtime_tasks SET state='EXECUTING' WHERE task_id='t'",
                            [],
                        )?;
                        Ok(())
                    })
                    .unwrap();
            }
        }
        assert_eq!(
            verify_output(&store, &identity(&replacement), &replacement, "first")
                .unwrap_err()
                .code(),
            "unknown_large_output_ref"
        );
        let third = store
            .write(|db| recover(db, &replacement, "second", "third"))
            .unwrap();
        assert_eq!(
            read(&third, "second").unwrap()["structuredContent"]["chunk"],
            "second failed\n"
        );
        assert_eq!(
            read(&third, "first").unwrap_err().code(),
            "unknown_large_output_ref"
        );
        assert_eq!(
            read(&third, "other-second").unwrap_err().code(),
            "unknown_large_output_ref"
        );
        store.write(|db| {
            let filename = "checkpoint.bin";
            writeln!(
                super::create_command_output(&output, filename)?,
                "checkpoint passed"
            )?;
            let fingerprints = crate::native_output_index::fingerprint(&mut File::open(
                output.join(filename),
            )?)?;
            db.execute(
                "INSERT INTO large_outputs VALUES ('checkpoint','t',?,'terminal',?,?,?,0,0,NULL,NULL,'now')",
                (&replacement.channel_id, &fingerprints.sha256, filename, fingerprints.size as i64),
            )?;
            fingerprints.persist(db, "checkpoint")?;
            let reference = "native-command:checkpoint";
            db.execute(
                "INSERT INTO runtime_requests VALUES ('t','checkpoint-command',?,'outside_command','bound',?)",
                (&replacement.channel_id, json!({"tool_call_ref":reference,"settled":true,
                    "complete":true,"exit_code":0,"large_output_id":"checkpoint"}).to_string()),
            )?;
            cortex_core::lifecycle::event_tx(db, "t", "WORKER_WAIT_CHANGED", json!({
                "kind":"dependency","status":"continued","revision":1,"node_id":"node",
                "wait_id":"dependency-checkpoint","assignment_ref":"replacement",
                "attempt_id":db.query_row("SELECT attempt_id FROM trusted_channels WHERE channel_id=?",
                    [&replacement.channel_id], |r| r.get::<_, String>(0))?,
                "channel_id":replacement.channel_id,"resumed_assignment":"third",
                "command_receipts":[{"request_key":"checkpoint-command","tool_call_ref":reference,
                    "exit_code":0}]
            }))?;
            Ok(())
        }).unwrap();
        let checkpoint = read(&third, "checkpoint").unwrap();
        assert_eq!(
            checkpoint["structuredContent"]["chunk"],
            "checkpoint passed\n"
        );
        assert_eq!(
            checkpoint["structuredContent"]["exit_status"]["exit_code"],
            0
        );
        assert_eq!(
            read(&sibling, "checkpoint").unwrap_err().code(),
            "unknown_large_output_ref"
        );
        assert_eq!(
            verify_output(&store, &identity(&third), &third, "checkpoint")
                .unwrap_err()
                .code(),
            "unknown_large_output_ref"
        );
        store
            .write(|db| {
                db.execute("UPDATE runtime_tasks SET revision=2 WHERE task_id='t'", [])?;
                db.execute(
                    "UPDATE runtime_nodes SET revision=2 WHERE node_id='node'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        assert_eq!(
            read(&third, "second").unwrap_err().code(),
            "unknown_large_output_ref"
        );
        assert_eq!(
            read(&third, "checkpoint").unwrap_err().code(),
            "unknown_large_output_ref"
        );
    }

    #[test]
    fn waited_host_output_crosses_only_the_same_node_dependency_checkpoint() {
        use super::{channels, read_output, verify_output, waits, File, ScratchDir, Store};
        use cortex_core::{
            channels::Principal,
            lifecycle::{event_tx, waits::dependency, TaskMachine},
            ports::ProcessObservation,
            scheduler::{reserve_tx, settle_tx, Reservation, ReservationKind},
            OpenMode, ProjectKey, StoreChannel,
        };
        use serde_json::json;
        use std::{io::Write, os::unix::fs::DirBuilderExt};
        let project = ScratchDir::create(&std::env::temp_dir()).unwrap();
        let store = Store::open(
            ProjectKey::new(&project.0, StoreChannel::Dev).unwrap(),
            OpenMode::Initialize,
        )
        .unwrap();
        let owner = TaskMachine::new(&store)
            .create("t", "wait for output", "owner")
            .unwrap();
        let directory = store.key().directory().join("t/.native-output");
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&directory)
            .unwrap();
        let reference = "native-command:0123456789ab-0123456789ab";
        let id = "lo_123456abcdef";
        let source = store.write(|db| {
            db.execute_batch(
                "UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t';
                 INSERT INTO runtime_nodes VALUES ('t',1,'node','worker-backend-dev','Run','[]','[]','execution','running','old',NULL);
                 INSERT INTO runtime_nodes VALUES ('t',1,'producer','worker-backend-dev','Supply','[]','[]','execution','pending',NULL,NULL);",
            )?;
            let source = channels::issue_tx(db, "t", &owner, Principal::Worker { assignment:"old" })?;
            channels::bind_session_tx(db, &source, "old-session")?;
            let identity = channels::authenticate(db, &source.channel_id, source.secret(), true)?;
            let reservation = reserve_tx(db, &Reservation {
                task:"t", connection:"engine", assignment:Some("old"), attempt:&identity.attempt,
                kind:ReservationKind::Worker, connection_limit:1,
            })?.unwrap();
            db.execute(
                "INSERT INTO runtime_requests VALUES ('t','run',?,'outside_command','bound',?)",
                (&source.channel_id,json!({"tool_call_ref":reference,"wait_supported":true,
                    "complete":false,"settled":false}).to_string()),
            )?;
            let waiting = waits::request_command_tx(db,&identity,&source.channel_id,"old-session",reference,"wait")?;
            assert_eq!(waiting["state"],"waiting");
            writeln!(super::create_command_output(&directory, "command.bin")?, "check passed")?;
            let hash = crate::native_output_index::fingerprint(&mut File::open(directory.join("command.bin"))?)?;
            db.execute(
                "INSERT INTO large_outputs VALUES (?,'t',?,'terminal',?,'command.bin',?,0,0,NULL,NULL,'now')",
                (id, &source.channel_id, &hash.sha256, hash.size as i64),
            )?;
            hash.persist(db,id)?;
            let reply = crate::native_sources::reply(json!({"tool_call_ref":reference,
                "wait_supported":true,"settled":true,"complete":true,"exit_code":0,"large_output_id":id}));
            db.execute(
                "UPDATE runtime_requests SET result_json=? WHERE task_id='t' AND actor=? AND request_key='run'",
                (json!({"complete":true,"reply":reply}).to_string(), &source.channel_id),
            )?;
            let mut wait = waits::current_tx(db,"t","old")?.unwrap();
            waits::refresh_command_tx(db, &mut wait, false)?;
            let delivery = waits::claim_tx(db,"t","old","old-session")?.unwrap();
            assert_eq!(delivery["wait"]["command_outcome"]["large_output_id"],id);
            assert!(waits::finish_tx(db,"t",waiting["wait_id"].as_str().unwrap(),
                delivery["wait"]["delivery_id"].as_str().unwrap(),None)?);
            let signal = dependency::request(db,&identity,&source.channel_id,&json!({
                "request_key":"dependency","completed_work":"Ran check","needed_result":"API",
                "blocker_evidence":"Missing schema","verification":"Check schema","next_action":"Use schema"
            }))?;
            let wait_id = signal["wait_id"].as_str().unwrap();
            dependency::checkpoint(db,&identity,&source.channel_id,&json!({
                "request_key":"checkpoint","wait_id":wait_id,"completed_work":"Ran check","next_action":"Use schema"
            }))?;
            let prompt = dependency::prompt(db,"t",dependency::pending(db,"t")?.unwrap())?;
            let coordinator = channels::issue_tx(db, "t", &owner, Principal::DependencyHandoff {
                wait:wait_id, snapshot:prompt["decision_snapshot"].as_str().unwrap(), repair:false,
            })?;
            channels::bind_session_tx(db, &coordinator, "coord-session")?;
            let actor = channels::authenticate(db,&coordinator.channel_id,coordinator.secret(),true)?;
            dependency::resolve(db,&actor,&coordinator.channel_id,&json!({
                "request_key":"link","wait_id":wait_id,"expected_plan":prompt["expected_plan"],"producer":"producer"
            }))?;
            channels::revoke_tx(db,&source.channel_id)?;
            assert!(settle_tx(db,&reservation,ProcessObservation::ConfirmedExited)?);
            db.execute("UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?", [&source.channel_id])?;
            dependency::park_settled(db,"t",None)?;
            Ok(source)
        }).unwrap();
        let (successor,identity) = store.write(|db| {
            let result = json!({"status":"completed","report_ref":"r_aaaaaaaaaaaa"});
            db.execute("UPDATE runtime_nodes SET status='completed',assignment_ref='p',result_json=? WHERE node_id='producer'",[result.to_string()])?;
            db.execute("INSERT INTO reports VALUES ('r_aaaaaaaaaaaa','t','report','result.md','now')",[])?;
            event_tx(db,"t","WORKER_COMPLETED",json!({"assignment_ref":"p","attempt_id":"producer-attempt","result":result}))?;
            db.execute("UPDATE runtime_nodes SET status='running',assignment_ref='new' WHERE node_id='node' AND status='pending'",[])?;
            dependency::consume(db,"t",1,"node","new")?;
            let brief = dependency::continuation(db,"t",1,"node","new")?.unwrap();
            let receipt = &brief["command_receipts"][0];
            assert_eq!(receipt["historical_command_ref"],reference);
            assert!(receipt.get("tool_call_ref").is_none());
            assert_eq!(receipt["large_output_id"],id);
            let successor = channels::issue_tx(db,"t",&owner,Principal::Worker { assignment:"new" })?;
            channels::bind_session_tx(db,&successor,"new-session")?;
            let identity = channels::authenticate(db,&successor.channel_id,successor.secret(),true)?;
            Ok((successor,identity))
        }).unwrap();
        let read = || {
            read_output(
                &store,
                &identity,
                &successor,
                &json!({"large_output_id":id}),
                false,
            )
        };
        let page = read().unwrap();
        assert_eq!(page["structuredContent"]["chunk"], "check passed\n");
        assert_eq!(page["structuredContent"]["complete"], true);
        assert_eq!(
            page["structuredContent"]["command_reference_available"],
            false
        );
        assert_eq!(
            verify_output(&store, &identity, &successor, id)
                .unwrap_err()
                .code(),
            "unknown_large_output_ref"
        );
        assert_eq!(
            crate::native_command_handles::status(&store, "t", &successor.channel_id, reference)
                .unwrap_err()
                .code(),
            "unknown_command_ref"
        );
        store.write(|db| {
            db.execute("INSERT INTO runtime_requests VALUES ('t','duplicate',?,'outside_command','bound',?)",
                (&source.channel_id,json!({"tool_call_ref":reference,"complete":true,"settled":true,"exit_code":0}).to_string()))?;
            Ok(())
        }).unwrap();
        assert_eq!(read().unwrap_err().code(), "unknown_large_output_ref");
    }

    #[tokio::test]
    async fn late_diagnostic_is_bounded_and_separate_from_receipt_capture() {
        let root = std::env::temp_dir().join(format!("cortex-late-test-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("late.bin");
        let late = super::LateCapture::new(std::fs::File::create(&path).unwrap());
        late.append(&vec![b'x'; super::LATE_OUTPUT_LIMIT + 17])
            .await
            .unwrap();
        late.file.lock().await.sync_all().unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().len() as usize,
            super::LATE_OUTPUT_LIMIT
        );
        assert!(late.truncated.load(std::sync::atomic::Ordering::SeqCst));
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn output_create_failure_is_reported_before_process_registration() {
        let result = create_command_output(Path::new("/dev/null"), "output.bin");
        assert!(matches!(
            result,
            Err(CoreError::Refused("command_output_create_failed"))
        ));
    }

    #[tokio::test]
    async fn host_group_wait_preserves_the_exact_nonzero_exit() {
        let mut child = tokio::process::Command::new("/bin/sh")
            .args(["-c", "exit 7"])
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            super::outside_group_exited(pid),
        )
        .await
        .unwrap()
        .unwrap();
        // The leader still belongs to this unreaped child, even though it
        // already exited. Its final status comes from the actual child wait.
        assert!(super::process_identity(pid).is_some());
        assert_eq!(child.wait().await.unwrap().code(), Some(7));
    }

    #[tokio::test]
    async fn process_tree_kills_a_descendant_that_enters_another_group() {
        let mut child = tokio::process::Command::new("/bin/sh")
            .args(["-c", "setsid /bin/sleep 30 & wait"])
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();
        let mut tree = ProcessTree::new(pid);
        tokio::time::sleep(Duration::from_millis(100)).await;
        tree.observe();
        assert!(
            tree.members.len() >= 1,
            "the detached child was not observed"
        );
        tree.kill();
        let _ = child.wait().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(tree
            .members
            .iter()
            .all(|(member, start)| { *member == pid || !process_is_running(*member, *start) }));
    }
}
// PID alone is not an identity: boot ID and /proc start ticks fence reuse.
fn process_identity(pid: u32) -> Option<Value> {
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields = stat
        .rsplit_once(") ")?
        .1
        .split_whitespace()
        .collect::<Vec<_>>();
    let start = fields.get(19)?.parse::<u64>().ok()?;
    Some(json!({"pid":pid,"boot_id":boot.trim(),"start_ticks":start}))
}
async fn retain_process(
    executor: &StoreExecutor,
    task: &str,
    reference: &str,
    pid: u32,
) -> CoreResult<()> {
    let identity = process_identity(pid);
    let task = task.to_owned();
    let reference = reference.to_owned();
    recv(executor.publication(move |store| {
        store.append_command_observation(
            &task,
            CommandObservationEvent::Process,
            json!({"ref":reference,"process_identity":identity}),
        )
    })?)
    .await
}
/// A non-child cannot regain wait status or lost pipe bytes after restart.
/// Report that handle as unknown, with a fresh leader observation, never as a
/// successful command or a safe process-group stop target. Do not signal a PID
/// which could have been recycled, and never launch the payload again.
pub(super) fn recover_commands(store: &Store) -> CoreResult<()> {
    if !store.needs_command_observation(OUTSIDE_LAUNCH_PROTOCOL)? {
        return Ok(());
    }
    store.write(|db| {
        let rows = db.prepare("SELECT task_id,request_key,actor,result_json FROM runtime_requests
            WHERE operation IN ('command_run','outside_command','project_git') AND (operation!='project_git' OR json_type(result_json,'$.checkout')='object') AND json_extract(result_json,'$.settled') IS NOT 1 AND json_extract(result_json,'$.complete') IS NOT 1")?
            .query_map([], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?)))?
            .collect::<Result<Vec<_>,_>>()?;
        for (task, key, actor, raw) in rows {
            let intent: Value = serde_json::from_str(&raw)?;
            if intent["handle"].is_object() || intent["launch_protocol"] == OUTSIDE_LAUNCH_PROTOCOL { continue; }
            let Some(reference) = intent["tool_call_ref"].as_str() else { continue };
            let prior: Option<String> = db.query_row("SELECT payload_json FROM runtime_events
                WHERE task_id=? AND type='NATIVE_COMMAND_PROCESS' AND json_extract(payload_json,'$.ref')=? ORDER BY id DESC LIMIT 1",
                (&task, reference), |r| r.get(0)).optional()?;
            let identity = prior.and_then(|p|serde_json::from_str::<Value>(&p).ok())
                .map(|p|p["process_identity"].clone()).unwrap_or(Value::Null);
            let observation = identity["pid"].as_u64().and_then(|p|u32::try_from(p).ok()).map(|pid| {
                match process_identity(pid) {
                    Some(current) if current == identity => "live",
                    Some(_) => "identity_mismatch",
                    None => "not_observable",
                }
            }).unwrap_or("identity_unavailable");
            let seen: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?
                AND type='NATIVE_COMMAND_RECOVERED' AND json_extract(payload_json,'$.ref')=?)",
                (&task, reference), |r| r.get(0))?;
            if !seen {
                lifecycle::event_tx(db, &task, "NATIVE_COMMAND_RECOVERED",
                    json!({"ref":reference,"request_key":key,"channel_id":actor,
                        "process_identity":identity,"leader_observation":observation,
                        "handle_state":"unknown","outcome":"unknown","replayed":false}))?;
            }
        }
        Ok(())
    })
}
#[cfg(test)]
mod recovery_tests {
    use super::*;
    use cortex_core::{lifecycle::TaskMachine, OpenMode, ProjectKey, StoreChannel};

    #[test]
    fn restart_preserves_a_recorded_exit_and_rejects_duplicate_finishes() {
        let project = ScratchDir::create(&std::env::temp_dir()).unwrap();
        let key = ProjectKey::new(&project.0, StoreChannel::Dev).unwrap();
        let store = Store::open(key.clone(), OpenMode::Initialize).unwrap();
        TaskMachine::new(&store)
            .create("t", "receipt", "owner")
            .unwrap();
        store
            .write(|db| {
                for (key, count) in [("single", 1), ("ambiguous", 2), ("shared", 1), ("wrong", 1)] {
                    let reference = format!("native-command:{key}");
                    let intent = json!({"tool_call_ref":reference,"complete":false});
                    db.execute(
                        "INSERT INTO runtime_requests VALUES
                         ('t',?,'gone','command_run','fixture',?)",
                        (key, intent.to_string()),
                    )?;
                    if key == "shared" {
                        db.execute(
                            "INSERT INTO runtime_requests VALUES
                             ('t',?,'other','command_run','fixture',?)",
                            (key, intent.to_string()),
                        )?;
                    }
                    for _ in 0..count {
                        let mut receipt =
                            json!({"tool_call_ref":reference,"observation":{"exit_code":7}});
                        if key == "wrong" {
                            receipt["request_key"] = json!("unrelated");
                        }
                        lifecycle::event_tx(
                            db,
                            "t",
                            "NATIVE_COMMAND_FINISHED",
                            json!({"receipt":receipt}),
                        )?;
                    }
                }
                Ok(())
            })
            .unwrap();
        drop(store);
        let store = Store::open(key, OpenMode::Initialize).unwrap();
        for expected in [1, 0] {
            let (settled, left) =
                crate::native_command_handles::resettle(&store, &Default::default(), true).unwrap();
            assert_eq!(settled, expected);
            assert_eq!(
                left,
                [
                    "t\0gone\0ambiguous",
                    "t\0gone\0shared",
                    "t\0other\0shared",
                    "t\0gone\0wrong",
                ]
            );
        }
        store
            .read(|db| {
                let raw: String = db.query_row(
                    "SELECT result_json FROM runtime_requests WHERE request_key='single'",
                    [],
                    |r| r.get(0),
                )?;
                let receipt: Value = serde_json::from_str(&raw)?;
                assert_eq!(receipt["exit_code"], 7);
                assert_eq!(receipt["failure"], "outcome_not_recorded");
                assert_eq!(receipt["complete"], false);
                assert_eq!(receipt["settled"], true);
                assert!(receipt["launched"].is_null());
                assert_eq!(
                    db.query_row(
                        "SELECT count(*) FROM runtime_events WHERE type='NATIVE_COMMAND_FINISHED'",
                        [],
                        |r| r.get::<_, i64>(0),
                    )?,
                    5
                );
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn retained_command_reference_requires_the_exact_owned_receipt() {
        let project = ScratchDir::create(&std::env::temp_dir()).unwrap();
        let store = Store::open(
            ProjectKey::new(&project.0, StoreChannel::Dev).unwrap(),
            OpenMode::Initialize,
        )
        .unwrap();
        let owner = TaskMachine::new(&store)
            .create("t", "receipt", "owner")
            .unwrap();
        let directory = store.key().directory().join("t/.native-output");
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&directory)
            .unwrap();
        let mut file = create_command_output(&directory, "retained.bin").unwrap();
        let reference = "native-command:1234abcdef567890abcdef12";
        let display = "native-command:[HIDDEN_SECRET:1234567890abcdef]";
        file.write_all(display.as_bytes()).unwrap();
        drop(file);
        let digest = digest(display.as_bytes());
        let credential = store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'", [])?;
            let credential = channels::issue_tx(db, "t", &owner, channels::Principal::Coordinator)?;
            channels::bind_session_tx(db, &credential, "fixture-session")?;
            db.execute("INSERT INTO large_outputs VALUES ('lo_fixture','t',?,'terminal',?,'retained.bin',?,0,7,NULL,NULL,'now')",
                (&credential.channel_id, &digest, display.len() as i64))?;
            Ok(credential)
        }).unwrap();
        let identity = store
            .read(|db| {
                channels::authenticate(db, &credential.channel_id, credential.secret(), true)
            })
            .unwrap();
        let page = || {
            read_output(
                &store,
                &identity,
                &credential,
                &json!({"large_output_id":"lo_fixture"}),
                false,
            )
            .unwrap()
        };
        assert_eq!(
            page()["structuredContent"]["command_reference_available"],
            false
        );
        let retain = |key, operation, wrapped| {
            store
                .write(|db| {
                    let mut receipt = json!({"tool_call_ref":reference,"settled":true,
                        "complete":true,"exit_code":7,"large_output_id":"lo_fixture"});
                    if operation == "outside_command" {
                        receipt["wait_supported"] = json!(wrapped);
                        let reply = crate::native_sources::reply(receipt.clone());
                        if wrapped {
                            receipt = json!({"complete":true, "reply":reply});
                        } else {
                            receipt["reply"] = reply;
                        }
                    }
                    db.execute(
                        "INSERT INTO runtime_requests VALUES ('t',?,?,?,'fixture',?)",
                        (key, &credential.channel_id, operation, receipt.to_string()),
                    )?;
                    Ok(())
                })
                .unwrap()
        };
        for (operation, wrapped) in [
            ("command_run", false),
            ("outside_command", false),
            ("outside_command", true),
        ] {
            retain("first", operation, wrapped);
            let observed = page();
            let body = &observed["structuredContent"];
            assert_eq!(body["output"], display);
            assert_eq!(body["tool_call_ref"], reference);
            let from_page = body["tool_call_ref"].as_str().unwrap();
            let receipt = crate::native_command_handles::status(
                &store,
                "t",
                &credential.channel_id,
                from_page,
            )
            .unwrap();
            assert_eq!(receipt["structuredContent"]["exit_code"], 7);
            retain("ambiguous", operation, false);
            assert!(page()["structuredContent"]["tool_call_ref"].is_null());
            assert_eq!(
                crate::native_command_handles::status(
                    &store,
                    "t",
                    &credential.channel_id,
                    reference
                )
                .unwrap_err()
                .code(),
                "unknown_command_ref"
            );
            store
                .write(|db| {
                    db.execute(
                        "DELETE FROM runtime_requests WHERE task_id='t' AND actor=?",
                        [&credential.channel_id],
                    )?;
                    Ok(())
                })
                .unwrap();
        }
    }

    #[tokio::test]
    async fn outside_scratch_error_is_terminal_without_launch() {
        let project = ScratchDir::create(&std::env::temp_dir()).unwrap();
        let root = project.0.clone();
        let key = ProjectKey::new(&root, StoreChannel::Dev).unwrap();
        let executor = Arc::new(StoreExecutor::open(key).unwrap());
        let credential = recv(executor.publication(|store| {
            let owner = TaskMachine::new(store).create("t", "outside fixture", "owner")?;
            store.write(|db| {
                db.execute("UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'", [])?;
                let c = channels::issue_tx(db, "t", &owner, channels::Principal::Coordinator)?;
                channels::bind_session_tx(db, &c, "fixture-session")?;
                access::switch_tx(db, "t", "auto", "fixture-auto", "acp_set_mode")?;
                db.execute("INSERT INTO runtime_requests VALUES ('t','scratch-failure',?,'outside_command','fixture',?)",
                    (&c.channel_id, json!({"complete":false,"mode":"auto"}).to_string()))?;
                Ok(c)
            })
        }).unwrap()).await.unwrap();
        // A project whose scratch directory cannot exist fails closed before launch,
        // never falling back to the system /tmp.
        std::fs::write(root.join(".tmp"), []).unwrap();
        let running = Running::default();
        let (_cancel, cancelled) = watch::channel(false);
        let mut launched = false;
        let args = json!({"argv":["/usr/bin/touch","effect"],"request_key":"scratch-failure"});
        let result = tokio::time::timeout(
            Duration::from_secs(8),
            outside_capture(
                executor.clone(),
                credential,
                running.clone(),
                root.clone(),
                &args,
                "auto",
                (cancelled, Default::default()),
                None,
                false,
                OutsideWait {
                    dispatch_approval: None,
                    started: None,
                    wire_cancel: None,
                    rule: "outside_command".into(),
                    decider: "mode:auto".into(),
                },
                &mut launched,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(!launched);
        assert!(!root.join("effect").exists());
        assert!(running.lock().await.is_empty());
        assert_eq!(result["outcome"], "not_started");
        assert_eq!(result["cause"], "scratch_create_failed");
        assert_eq!(result["launched"], false);
        assert_eq!(result["settled"], true);
        let retained = recv(executor.read(|db| {
            let raw: String = db.query_row("SELECT result_json FROM runtime_requests WHERE request_key='scratch-failure'", [], |row| row.get(0))?;
            let counts = db.query_row("SELECT count(*) FILTER (WHERE type='NATIVE_COMMAND_PROCESS'),
                count(*) FILTER (WHERE type='NATIVE_COMMAND_FINISHED') FROM runtime_events WHERE task_id='t'",
                [], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?;
            Ok((serde_json::from_str::<Value>(&raw)?, counts))
        }).unwrap()).await.unwrap();
        assert_eq!(retained.0["settled"], true);
        assert_eq!(retained.0["launched"], false);
        assert_eq!(retained.1, (0, 1));
        tokio::task::spawn_blocking(move || drop(executor))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn queued_outside_command_never_launches_after_cancellation_or_scope_change_or_expiry() {
        for reason in ["wire", "scope", "deadline", "parked_stop"] {
            let project = ScratchDir::create(&std::env::temp_dir()).unwrap();
            let root = project.0.clone();
            let key = ProjectKey::new(&root, StoreChannel::Dev).unwrap();
            let executor = Arc::new(StoreExecutor::open(key).unwrap());
            let credential = recv(executor.publication(|store| {
                let owner = TaskMachine::new(store).create("t", "admission fixture", "owner")?;
                store.write(|db| {
                    db.execute("UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'", [])?;
                    let c = channels::issue_tx(db, "t", &owner, channels::Principal::Coordinator)?;
                    channels::bind_session_tx(db, &c, "fixture-session")?;
                    access::switch_tx(db, "t", "auto", "fixture-auto", "acp_set_mode")?;
                    db.execute("INSERT INTO runtime_requests VALUES ('t','queued',?,'outside_command','fixture',?)",
                        (&c.channel_id, json!({"complete":false,"mode":"auto"}).to_string()))?;
                    Ok(c)
                })
            }).unwrap()).await.unwrap();
            let ns = format!("cortex.test.{}", crate::native_effects::identity().unwrap());
            let held = crate::native_resources::hold_command_cycle_for_test(&ns);
            let running = Running::default();
            let (owner, cancelled) = watch::channel(false);
            let stop_origin = StopOrigin::default();
            let (wire, wire_cancel) = watch::channel(false);
            let request = cortex_engine::broker::CommandRequest::new(
                wire_cancel,
                Duration::from_secs(if reason == "deadline" { 2 } else { 8 }),
            );
            let args = json!({"argv":["/usr/bin/touch","effect"],"request_key":"queued"});
            let mut launched = false;
            let command = crate::native_resources::COMMAND_NAMESPACE_FIXTURE.scope(
                ns,
                outside_capture(
                    executor.clone(),
                    credential,
                    running.clone(),
                    root.clone(),
                    &args,
                    "auto",
                    (cancelled, stop_origin.clone()),
                    None,
                    false,
                    OutsideWait {
                        dispatch_approval: None,
                        started: None,
                        wire_cancel: Some(request.clone()),
                        rule: "outside_command".into(),
                        decider: "mode:auto".into(),
                    },
                    &mut launched,
                ),
            );
            let change = async {
                loop {
                    let wait = recv(executor.read(|db| Ok(db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM runtime_events
                            WHERE type='NATIVE_RESOURCE_WAITING' AND json_extract(payload_json,'$.reason')='memory_reserve')",
                        [], |r| r.get::<_, bool>(0),
                    )?)).unwrap()).await.unwrap();
                    if wait {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                if matches!(reason, "scope" | "parked_stop") {
                    assert!(request.park(Duration::from_millis(200)));
                    wire.send_replace(true);
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    assert_eq!(request.refusal(), None);
                }
                match reason {
                    "parked_stop" => {
                        crate::native_owner_controls::request_stop(
                            &owner,
                            &stop_origin,
                            StopReason::OwnerStopped,
                        );
                    }
                    "wire" => {
                        wire.send_replace(true);
                    }
                    "scope" => {
                        recv(
                            executor
                                .write(|db| {
                                    lifecycle::event_tx(
                                        db,
                                        "t",
                                        "USER_STEERING",
                                        json!({"deny_write":["effect"],"allow_write":[]}),
                                    )?;
                                    Ok(())
                                })
                                .unwrap(),
                        )
                        .await
                        .unwrap();
                    }
                    "deadline" => {} // Caller stays connected, with no wire cancellation.
                    _ => unreachable!(),
                }
            };
            let (result, ()) = tokio::time::timeout(Duration::from_secs(8), async {
                tokio::join!(command, change)
            })
            .await
            .unwrap();
            assert_eq!(
                result.unwrap_err().code(),
                match reason {
                    "parked_stop" => "owner_stopped",
                    "wire" => "command_cancelled_before_start",
                    "scope" => "channel_or_access_changed",
                    "deadline" => "command_request_expired_before_start",
                    _ => unreachable!(),
                }
            );
            drop(held);
            assert!(!launched);
            assert!(!root.join("effect").exists());
            assert!(running.lock().await.is_empty());
            let launches = recv(executor.read(|db| Ok(db.query_row(
                "SELECT count(*) FROM runtime_events WHERE type IN ('NATIVE_COMMAND_STARTED','NATIVE_COMMAND_PROCESS')",
                [], |r| r.get::<_, i64>(0),
            )?)).unwrap()).await.unwrap();
            assert_eq!(launches, 0);
            tokio::task::spawn_blocking(move || drop(executor))
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn restart_keeps_exact_process_identity_and_unknown_handle_without_relaunch() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!(
            "command-recovery-{}",
            crate::native_effects::identity().unwrap()
        ));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let key = ProjectKey::new(&root, StoreChannel::Dev).unwrap();
        let store = Store::open(key.clone(), OpenMode::Initialize).unwrap();
        TaskMachine::new(&store)
            .create("t", "recovery", "owner")
            .unwrap();
        let mut child = Command::new("/bin/sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();
        let identity = process_identity(pid).unwrap();
        let mut reused = identity.clone();
        reused["start_ticks"] = json!(0);
        store.write(|db|{
            for (reference,identity) in [("live",identity.clone()),("reused",reused),("unbound",Value::Null)] {
                db.execute("INSERT INTO runtime_requests VALUES ('t',?,'old-channel','command_run','bound',?)",
                    (reference,json!({"complete":false,"tool_call_ref":reference,"argv":["/bin/false"]}).to_string()))?;
                lifecycle::event_tx(db,"t","NATIVE_COMMAND_PROCESS",json!({"ref":reference,"process_identity":identity}))?;
            }
            Ok(())
        }).unwrap();
        drop(store);
        let store = Store::open(key, OpenMode::RuntimeValidate).unwrap();
        recover_commands(&store).unwrap();
        recover_commands(&store).unwrap();
        let values:Vec<Value>=store.read(|db| Ok(db.prepare("SELECT payload_json FROM runtime_events WHERE type='NATIVE_COMMAND_RECOVERED' ORDER BY id")?
            .query_map([],|r|Ok(serde_json::from_str::<Value>(&r.get::<_,String>(0)?).unwrap()))?
            .collect::<Result<Vec<_>,_>>()?)).unwrap();
        assert_eq!(values.len(), 3);
        assert_eq!(values[0]["leader_observation"], "live");
        assert_eq!(values[0]["process_identity"], identity);
        assert_eq!(values[1]["leader_observation"], "identity_mismatch");
        assert_eq!(values[2]["leader_observation"], "identity_unavailable");
        assert!(values
            .iter()
            .all(|v| v["handle_state"] == "unknown" && v["replayed"] == false));
        assert!(
            child.try_wait().unwrap().is_none(),
            "recovery must not signal an unadopted process"
        );
        child.kill().await.unwrap();
        child.wait().await.unwrap();
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }
}
fn process_start_ticks(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(") ")?
        .1
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()
}

#[cfg(test)]
fn process_is_running(pid: u32, start: u64) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some((_, rest)) = stat.rsplit_once(") ") else {
        return false;
    };
    let fields = rest.split_whitespace().collect::<Vec<_>>();
    fields.get(0) != Some(&"Z")
        && fields.get(19).and_then(|value| value.parse().ok()) == Some(start)
}

fn signal_exact(pid: u32, start: u64) {
    #[cfg(target_os = "linux")]
    {
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        if fd >= 0 {
            if process_start_ticks(pid) == Some(start) {
                unsafe { libc::syscall(libc::SYS_pidfd_send_signal, fd, libc::SIGKILL, 0, 0) };
            }
            unsafe { libc::close(fd as libc::c_int) };
            return;
        }
    }
    if process_start_ticks(pid) == Some(start) {
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    }
}

fn process_children(pid: u32) -> Vec<u32> {
    std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))
        .ok()
        .into_iter()
        .flat_map(|raw| {
            raw.split_whitespace()
                .filter_map(|child| child.parse::<u32>().ok())
                .collect::<Vec<_>>()
        })
        .collect()
}

/// A process group does not contain descendants that deliberately call setsid(2).
/// Keep exact PID/start-time identities observed while the leader is alive, then
/// signal only those identities after the group kill. This remains bounded to one
/// command tree and cannot target a recycled PID or another service process.
struct ProcessTree {
    root: u32,
    root_start_ticks: Option<u64>,
    members: BTreeMap<u32, u64>,
}

const PROCESS_TREE_MAX_MEMBERS: usize = 4096;

impl ProcessTree {
    fn new(root: u32) -> Self {
        Self {
            root,
            root_start_ticks: None,
            members: BTreeMap::new(),
        }
    }

    fn observe(&mut self) {
        if self.root_start_ticks.is_none() {
            self.root_start_ticks = process_start_ticks(self.root);
        }
        if self
            .root_start_ticks
            .is_some_and(|start| process_start_ticks(self.root) != Some(start))
        {
            return;
        }
        let mut pending = vec![self.root];
        let mut seen = BTreeMap::new();
        while let Some(parent) = pending.pop() {
            if seen.insert(parent, ()).is_some() {
                continue;
            }
            for child in process_children(parent) {
                let Some(start) = process_start_ticks(child) else {
                    continue;
                };
                if let Some(previous) = self.members.get(&child) {
                    if *previous != start {
                        continue;
                    }
                } else if self.members.len() >= PROCESS_TREE_MAX_MEMBERS {
                    continue;
                }
                self.members.insert(child, start);
                pending.push(child);
            }
        }
        self.members
            .retain(|pid, start| process_start_ticks(*pid) == Some(*start));
    }

    fn kill(&mut self) {
        self.observe();
        if self
            .root_start_ticks
            .is_some_and(|start| process_start_ticks(self.root) == Some(start))
        {
            unsafe { libc::kill(-(self.root as i32), libc::SIGKILL) };
        }
        for (&pid, &start) in self.members.iter().rev() {
            if pid != self.root && process_start_ticks(pid) == Some(start) {
                signal_exact(pid, start);
            }
        }
    }
}

struct Group(Option<u32>);
impl Group {
    fn kill(&mut self) {
        if let Some(pid) = self.0.take() {
            unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
        }
    }
}
impl Drop for Group {
    fn drop(&mut self) {
        self.kill();
    }
}
/// The bounded post-kill drain is diagnostic and separate from the primary output.
const LATE_OUTPUT_LIMIT: usize = 1024 * 1024;

struct LateCapture {
    file: Mutex<File>,
    bytes: AtomicUsize,
    truncated: AtomicBool,
}
impl LateCapture {
    fn new(file: File) -> Self {
        Self {
            file: Mutex::new(file),
            bytes: AtomicUsize::new(0),
            truncated: AtomicBool::new(false),
        }
    }
    async fn append(&self, buf: &[u8]) -> CoreResult<()> {
        let old = self
            .bytes
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                Some(n.saturating_add(buf.len().min(LATE_OUTPUT_LIMIT.saturating_sub(n))))
            })
            .unwrap_or(0);
        if old >= LATE_OUTPUT_LIMIT {
            self.truncated.store(true, Ordering::SeqCst);
            return Ok(());
        }
        let take = buf.len().min(LATE_OUTPUT_LIMIT - old);
        if take < buf.len() {
            self.truncated.store(true, Ordering::SeqCst);
        }
        self.file.lock().await.write_all(&buf[..take])?;
        Ok(())
    }
}

async fn drain_outside(
    mut reader: impl AsyncRead + Unpin,
    capture: Arc<Mutex<Option<File>>>,
    late: Arc<LateCapture>,
) -> CoreResult<()> {
    let mut buf = [0; 8192];
    loop {
        let count = reader.read(&mut buf).await?;
        if count == 0 {
            return Ok(());
        }
        if let Some(file) = capture.lock().await.as_mut() {
            file.write_all(&buf[..count])?;
        } else {
            late.append(&buf[..count]).await?;
        }
    }
}

async fn drain(mut r: impl AsyncRead + Unpin, output: Arc<Mutex<File>>) -> CoreResult<()> {
    let mut buf = [0; 8192];
    loop {
        let n = r.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        output.lock().await.write_all(&buf[..n])?;
    }
    Ok(())
}
pub(super) fn denials(db: &rusqlite::Connection, task: &str) -> CoreResult<Vec<String>> {
    // The owner's write denials in force (lifted ones excluded), sorted.
    let paths = cortex_core::lifecycle::steering::write_denials(db, task)?;
    for path in &paths {
        safe(path)?;
    }
    Ok(paths)
}
/// Whether a command is a recognised local file deletion (`rm`, `unlink`, `rmdir`,
/// `shred`, `find -delete`, `--delete`, `git clean|rm`) in a command position, directly,
/// past wrappers, or inside a shell script (`sh -c`). Text that only mentions such a
/// word is not a deletion: a remote command string of `ssh`/`scp`, the code of an
/// interpreter (`python -c`, `node -e`), SQL or any quoted argument. A conservative
/// consent detector, never a hostile-code parser.
pub(super) fn deletion(argv: &[String]) -> bool {
    let mut i = 0;
    while let Some(word) = argv.get(i).map(String::as_str) {
        let name = program(word);
        let assignment = word.split_once('=').is_some_and(|(k, _)| {
            !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        });
        if WRAPPERS.contains(&name)
            || PRIVILEGED.contains(&name)
            || matches!(word, "{" | "}")
            || word.starts_with('-')
            || assignment
            || word
                .trim_end_matches(['s', 'm', 'h', 'd'])
                .parse::<f64>()
                .is_ok()
        {
            i += 1;
        } else {
            break;
        }
    }
    let Some(first) = argv.get(i) else {
        return false;
    };
    let name = program(first);
    let rest = &argv[i + 1..];
    match name {
        "rm" | "unlink" | "rmdir" | "shred" => true,
        // A deletion on a remote host is not a local file deletion.
        "ssh" | "scp" | "sftp" | "mosh" | "autossh" => false,
        "git" => rest.iter().any(|a| matches!(a.as_str(), "clean" | "rm")),
        "sh" | "bash" | "dash" | "zsh" => rest
            .iter()
            .filter(|a| !a.starts_with('-'))
            .any(|script| shell_commands(script).iter().any(|c| deletion(c))),
        _ => {
            if name.starts_with("python")
                || matches!(
                    name,
                    "node" | "nodejs" | "perl" | "ruby" | "php" | "deno" | "bun"
                )
            {
                return false;
            }
            if rest.iter().any(|a| a == "-delete" || a == "--delete") {
                return true;
            }
            // `docker exec ... sh -c '...'` and similar.
            rest.iter()
                .position(|a| matches!(program(a), "sh" | "bash" | "dash" | "zsh"))
                .is_some_and(|p| deletion(&rest[p..]))
        }
    }
}
/// The simple commands of a shell script as words, quote-aware: `;|&()` and newlines
/// separate commands outside quotes, here-document bodies are skipped.
pub(super) fn shell_commands(script: &str) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    let (mut cmd, mut word): (Vec<String>, Option<String>) = (Vec::new(), None);
    let (mut single, mut double) = (false, false);
    let mut heredocs: Vec<String> = Vec::new();
    let chars: Vec<char> = script.chars().collect();
    let mut i = 0;
    macro_rules! end_word {
        () => {
            if let Some(w) = word.take() {
                cmd.push(w);
            }
        };
    }
    macro_rules! end_cmd {
        () => {
            end_word!();
            if !cmd.is_empty() {
                out.push(std::mem::take(&mut cmd));
            }
        };
    }
    while i < chars.len() {
        let c = chars[i];
        if single {
            if c == '\'' {
                single = false;
            } else {
                word.get_or_insert_with(String::new).push(c);
            }
        } else if double {
            match c {
                '"' => double = false,
                '\\' if i + 1 < chars.len() => {
                    i += 1;
                    word.get_or_insert_with(String::new).push(chars[i]);
                }
                _ => word.get_or_insert_with(String::new).push(c),
            }
        } else {
            match c {
                '\'' => {
                    single = true;
                    word.get_or_insert_with(String::new);
                }
                '"' => {
                    double = true;
                    word.get_or_insert_with(String::new);
                }
                '\\' if i + 1 < chars.len() => {
                    i += 1;
                    word.get_or_insert_with(String::new).push(chars[i]);
                }
                '<' if chars.get(i + 1) == Some(&'<') && chars.get(i + 2) != Some(&'<') => {
                    i += 2;
                    if chars.get(i) == Some(&'-') {
                        i += 1;
                    }
                    while chars.get(i).is_some_and(|c| *c == ' ' || *c == '\t') {
                        i += 1;
                    }
                    let mut tag = String::new();
                    while let Some(&t) = chars.get(i) {
                        if t.is_whitespace() || ";|&()<>".contains(t) {
                            break;
                        }
                        if !"'\"\\".contains(t) {
                            tag.push(t);
                        }
                        i += 1;
                    }
                    heredocs.push(tag);
                    end_word!();
                    continue;
                }
                '\n' => {
                    end_cmd!();
                    for tag in heredocs.drain(..) {
                        i += 1;
                        while i < chars.len() {
                            let end = chars[i..]
                                .iter()
                                .position(|c| *c == '\n')
                                .map_or(chars.len(), |p| i + p);
                            let line: String = chars[i..end].iter().collect();
                            i = end + 1;
                            if line.trim() == tag {
                                break;
                            }
                        }
                        i = i.min(chars.len() + 1) - 1;
                    }
                }
                ';' | '|' | '&' | '(' | ')' | '`' => {
                    end_cmd!();
                }
                c if c.is_whitespace() => end_word!(),
                c => word.get_or_insert_with(String::new).push(c),
            }
        }
        i += 1;
    }
    end_cmd!();
    out
}
/// Programs that gain root: they cannot work in the command sandbox (no_new_privs).
const PRIVILEGED: &[&str] = &["sudo", "pkexec", "doas"];
/// Programs that run the rest of their argv as a command.
const WRAPPERS: &[&str] = &[
    "env", "exec", "nice", "nohup", "timeout", "command", "time", "stdbuf", "ionice", "setsid",
    "xargs", "then", "do", "else", "elif", "if", "while", "until", "!",
];
fn program(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}
/// Whether one simple command's words start a privileged program, past wrappers,
/// their options and numbers, and variable assignments.
fn privileged_words<'a>(words: impl IntoIterator<Item = &'a str>) -> bool {
    for word in words {
        let name = program(word);
        if PRIVILEGED.contains(&name) {
            return true;
        }
        let assignment = word.split_once('=').is_some_and(|(k, _)| {
            !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        });
        if WRAPPERS.contains(&name)
            || word.starts_with('-')
            || assignment
            || word
                .trim_end_matches(['s', 'm', 'h', 'd'])
                .parse::<f64>()
                .is_ok()
        {
            continue;
        }
        return false;
    }
    false
}
/// A command that sleeps longer than this many seconds is a polling workaround, not work:
/// `external_job_wait` observes a running job without holding a command open.
const LONG_SLEEP_SECONDS: f64 = 60.0;

/// The seconds one simple command sleeps when it starts `sleep` (past wrappers, options
/// and variable assignments); zero for any other command.
fn sleep_seconds(words: &[String]) -> f64 {
    let mut i = 0;
    while let Some(word) = words.get(i).map(String::as_str) {
        let assignment = word.split_once('=').is_some_and(|(k, _)| {
            !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        });
        if WRAPPERS.contains(&program(word))
            || word.starts_with('-')
            || assignment
            || word
                .trim_end_matches(['s', 'm', 'h', 'd'])
                .parse::<f64>()
                .is_ok()
        {
            i += 1;
        } else {
            break;
        }
    }
    if words.get(i).is_none_or(|word| program(word) != "sleep") {
        return 0.0;
    }
    let mut total = 0.0;
    for word in &words[i + 1..] {
        let (digits, unit) = match word.char_indices().last() {
            Some((at, c @ ('s' | 'm' | 'h' | 'd'))) => (&word[..at], c),
            _ => (word.as_str(), 's'),
        };
        let seconds = if matches!(word.as_str(), "infinity" | "inf") {
            f64::INFINITY
        } else if let Ok(n) = digits.parse::<f64>() {
            n * match unit {
                'm' => 60.0,
                'h' => 3_600.0,
                'd' => 86_400.0,
                _ => 1.0,
            }
        } else {
            break;
        };
        total += seconds;
    }
    total
}

/// Whether a `command_run` argv sleeps longer than [`LONG_SLEEP_SECONDS`]: `sleep N`
/// directly, past wrappers, or in a command position of an `sh`/`bash`/`dash`/`zsh`
/// script. A worker that sleeps to wait for a job has `external_job_wait`.
pub(super) fn long_sleep(argv: &[String]) -> bool {
    if sleep_seconds(argv) > LONG_SLEEP_SECONDS {
        return true;
    }
    let Some(shell) = argv
        .iter()
        .position(|w| matches!(program(w), "sh" | "bash" | "dash" | "zsh"))
    else {
        return false;
    };
    argv[shell + 1..]
        .iter()
        .filter(|a| !a.starts_with('-'))
        .any(|script| {
            shell_commands(script)
                .iter()
                .any(|command| sleep_seconds(command) > LONG_SLEEP_SECONDS)
        })
}

/// Programs that start a nested unprivileged user-namespace sandbox.
const NESTED_SANDBOX_PROGRAMS: [&str; 3] = ["bwrap", "bubblewrap", "unshare"];

/// Whether a `command_run` argv explicitly starts a nested sandbox program, directly,
/// past wrappers, or in a command position of an `sh`/`bash`/`dash`/`zsh` script. A
/// routing decision from argv only: a test suite that starts bubblewrap internally is
/// not recognized here and is told apart by the dynamic tool note and the host fact.
pub(super) fn needs_nested_sandbox(argv: &[String]) -> bool {
    // The command word: past wrappers, their options and numbers, and assignments.
    fn starts_nested(words: &[String]) -> bool {
        words
            .iter()
            .find(|w| {
                !(w.starts_with('-')
                    || w.contains('=')
                    || w.bytes().all(|b| b.is_ascii_digit() || b == b'.')
                    || matches!(
                        program(w),
                        "env" | "timeout" | "nice" | "time" | "command" | "exec" | "nohup"
                    ))
            })
            .is_some_and(|w| NESTED_SANDBOX_PROGRAMS.contains(&program(w)))
    }
    if starts_nested(argv) {
        return true;
    }
    let Some(shell) = argv
        .iter()
        .position(|w| matches!(program(w), "sh" | "bash" | "dash" | "zsh"))
    else {
        return false;
    };
    argv[shell + 1..]
        .iter()
        .filter(|a| !a.starts_with('-'))
        .any(|script| {
            shell_commands(script)
                .iter()
                .any(|command| starts_nested(command))
        })
}

/// Whether a `command_run` argv starts `sudo`, `pkexec` or `doas`, directly, through
/// a wrapper (`env`, `timeout`, ...) or in a command position of a `sh`/`bash`/`dash`/
/// `zsh` script. A routing decision, not a security boundary: a privileged program
/// hidden in a script may emit an advisory `sandbox_privilege` diagnostic.
pub(super) fn privileged(argv: &[String]) -> bool {
    if privileged_words(argv.iter().map(String::as_str)) {
        return true;
    }
    let Some(shell) = argv
        .iter()
        .position(|w| matches!(program(w), "sh" | "bash" | "dash" | "zsh"))
    else {
        return false;
    };
    argv[shell + 1..]
        .iter()
        .filter(|a| !a.starts_with('-'))
        .any(|script| {
            script
                .split(|c: char| ";|&()\n`{}".contains(c) || c == '$')
                .any(|command| {
                    privileged_words(
                        command
                            .split_whitespace()
                            .map(|w| w.trim_matches(|c| c == '\'' || c == '"' || c == '\\')),
                    )
                })
        })
}

/// Commands that can change host services, containers, mounts, networking, or
/// accounts. These require an explicit owner decision in Auto. The classifier is
/// deliberately conservative and is only used to choose the consent route.
pub(super) fn administrative(argv: &[String]) -> bool {
    let mut words = argv.iter().map(String::as_str);
    let command = words.find(|word| {
        let duration = word
            .trim_end_matches(['s', 'm', 'h', 'd'])
            .parse::<f64>()
            .is_ok();
        !WRAPPERS.contains(&program(word))
            && !word.starts_with('-')
            && !duration
            && !word.split_once('=').is_some_and(|(key, _)| {
                !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            })
    });
    match command.map(program) {
        Some(
            "sudo" | "pkexec" | "doas" | "systemd-run" | "mount" | "umount" | "udisksctl"
            | "iptables" | "ip6tables" | "nft" | "firewall-cmd" | "nmcli" | "useradd" | "userdel"
            | "usermod" | "groupadd" | "groupdel" | "groupmod" | "reboot" | "shutdown" | "poweroff"
            | "halt",
        ) => true,
        Some("docker" | "podman" | "nerdctl") => !matches!(
            words.next(),
            None | Some("--version" | "-v" | "--help" | "help")
        ),
        Some("systemctl" | "service" | "rc-service") => words.any(|arg| {
            matches!(
                arg,
                "start"
                    | "stop"
                    | "restart"
                    | "reload"
                    | "enable"
                    | "disable"
                    | "mask"
                    | "unmask"
                    | "daemon-reload"
                    | "reset-failed"
            )
        }),
        Some("sh" | "bash" | "dash" | "zsh") => {
            // Only the argument to -c (including -lc) contains shell commands.
            words.any(|arg| arg.starts_with('-') && !arg.starts_with("--") && arg.contains('c'))
                && words.next().is_some_and(|script| {
                    shell_commands(script).iter().any(|cmd| administrative(cmd))
                })
        }
        _ => false,
    }
}
/// The store must contain trusted supervisor evidence for this exact attempt.
fn eligible_prestart_receipt(receipt: &Value) -> bool {
    receipt["settled"] == true
        && receipt["complete"] == false
        && receipt["failure"] == "command_not_started"
        && receipt["launched"] == false
        && receipt["settlement_evidence"]
            == crate::native_command_handles::PRESTART_LAUNCHER_FAILURE
}
/// The outside_command request a rerouted command_run becomes: the identical argv,
/// cwd and timeout under a derived request key, so a replay finds the same receipt.
fn reroute_request(
    args: &Value,
    argv: &[String],
    cwd: &std::path::Path,
    reason: &'static str,
    first: Option<Value>,
) -> CoreResult<(Value, Value)> {
    let key = args["request_key"]
        .as_str()
        .ok_or(CoreError::Refused("invalid_request"))?;
    let mut outside = json!({"argv":argv,"cwd":cwd,
        "timeout_seconds":args["timeout_seconds"].as_u64()
            .unwrap_or(crate::native_command_handles::DEFAULT_COMMAND_TIMEOUT_SECONDS),
        "request_key":format!("{key}.host")});
    if args["allow_wait"] == true {
        outside["allow_wait"] = json!(true);
    }
    let mut note =
        json!({"from":"command_run","reason":reason,"request_key":key,"sandbox_receipt":first});
    if args["timeout_seconds"].is_null() {
        note["timeout_default"] = json!(true);
    }
    Ok((outside, note))
}
/// Runs a writing worker's command_run on the host through the outside_command
/// consent route (Auto answers it; Guarded and Development ask the owner) and answers
/// that route's receipt, or its refusal, each naming why.
#[allow(clippy::too_many_arguments)]
async fn reroute(
    executor: Arc<StoreExecutor>,
    credential: Credential,
    root: PathBuf,
    permissions: Option<Arc<dyn ClientPermissions>>,
    protected_roots: Vec<PathBuf>,
    running: Running,
    outside: Value,
    note: Value,
) -> CoreResult<Value> {
    let reply = crate::native_access::execute_rerouted(
        executor,
        credential,
        root,
        permissions,
        protected_roots,
        running,
        outside,
        note.clone(),
    )
    .await?;
    let mut reply = crate::native_tool_errors::enrich(reply);
    if reply["isError"] == true && reply["structuredContent"].is_object() {
        reply["structuredContent"]["rerouted"] = note;
    }
    Ok(reply)
}
/// Bind the consent route only to this attempt's settled pre-launch receipt.
async fn mark_rerouted(
    executor: &StoreExecutor,
    credential: &Credential,
    key: &str,
    reference: String,
    to: Value,
) -> CoreResult<bool> {
    let c = credential.clone();
    let key = key.to_owned();
    recv(executor.write(move |db| {
        let i = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
        let raw: Option<String> = db
            .query_row(
                "SELECT result_json FROM runtime_requests
                 WHERE task_id=? AND actor=? AND request_key=? AND operation='command_run'",
                (&i.task, &c.channel_id, &key),
                |r| r.get(0),
            )
            .optional()?;
        let Some(raw) = raw else {
            return Ok(false);
        };
        let receipt: Value = serde_json::from_str(&raw)?;
        if !eligible_prestart_receipt(&receipt)
            || receipt["tool_call_ref"] != reference
            || !receipt["rerouted_to"].is_null()
        {
            return Ok(false);
        }
        let updated = db.execute(
            "UPDATE runtime_requests SET result_json=json_set(result_json,'$.rerouted_to',json(?))
             WHERE task_id=? AND actor=? AND request_key=? AND operation='command_run'",
            (to.to_string(), &i.task, &c.channel_id, &key),
        )?;
        Ok(updated == 1)
    })?)
    .await
}
pub(super) fn scoped_authority(
    db: &rusqlite::Transaction<'_>,
    i: &Identity,
    root: &std::path::Path,
) -> CoreResult<Vec<String>> {
    scoped_command_authority(db, i, root, None)
}

pub(super) fn scoped_command_authority(
    db: &rusqlite::Transaction<'_>,
    i: &Identity,
    root: &std::path::Path,
    released: Option<&str>,
) -> CoreResult<Vec<String>> {
    if crate::native_project::identity_root(db, i)? != root {
        return Err(CoreError::Refused("project_context_conflict"));
    }
    let assignment = i
        .assignment
        .as_deref()
        .ok_or(CoreError::Refused("worker_required"))?;
    if let Some(reference) = released {
        waits::check_command_lease_tx(db, &i.task, assignment, reference)?;
    } else {
        waits::check_mutation_tx(db, &i.task, assignment)?;
    }
    if crate::native_engine_policy::read_only(i) {
        Ok(Vec::new())
    } else {
        crate::native_project::effective_write_scope(db, i)
    }
}

pub(super) async fn execute(
    executor: Arc<StoreExecutor>,
    credential: Credential,
    root: PathBuf,
    permissions: Option<Arc<dyn ClientPermissions>>,
    protected_roots: Vec<PathBuf>,
    running: Running,
    name: &str,
    args: Value,
    scoped: bool,
    worktree: Option<String>,
) -> CoreResult<Value> {
    // Read-only Git context is the same host-side observation for every engine and role.
    let scoped = scoped && name != "project_git";
    let call_started = std::time::Instant::now();
    let mut phases = serde_json::Map::new();
    let name = name.to_owned();
    let linked = worktree.is_some();
    let c = credential.clone();
    let a = args.clone();
    let n = name.clone();
    let hash = digest(&serde_json::to_vec(&json!([name, args]))?);
    let h = hash.clone();
    let root_for_auth = root.clone();
    let worktree_for_auth = worktree.clone();
    let (i,mode,scopes,saved,output_dir,checkout)=recv(executor.publication(move|store|{
        let i=store.read(|db|channels::authenticate(db,&c.channel_id,c.secret(),true))?;
        let checkout = if linked {
            crate::native_project::checkout_binding(store, &i)?
        } else { None };
        if linked && !checkout.as_ref().is_some_and(|v| v["id"].as_str() == worktree_for_auth.as_deref()
            && v["root"].as_str().map(std::path::Path::new) == Some(root_for_auth.as_path())) {
            return Err(CoreError::Refused("worktree_binding_invalid"));
        }
        let mode=store.read(|db|access::current(db,&i.task))?;
        let saved:Option<(String,String,String)>=store.read(|db|Ok(db.query_row("SELECT operation,digest,result_json FROM runtime_requests WHERE task_id=? AND actor=? AND request_key=?",
            (&i.task,&c.channel_id,a["request_key"].as_str()),|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?))?;
        if let Some((op,hash,v))=saved {if op!=n||hash!=h{return Err(CoreError::Refused("request_key_conflict"));}let v:Value=serde_json::from_str(&v)?;
            if linked && v.get("checkout") != checkout.as_ref() {
                return Err(CoreError::Refused("worktree_receipt_binding_mismatch"));
            }
            let value = if n == "command_run" || linked {
                let mut status = crate::native_command_handles::public_status(store,&i.task,&v)?;
                if n == "command_run" && a["allow_wait"] == true && i.assignment.is_some()
                    && status["settled"] == false
                {
                    let reference = v["tool_call_ref"].as_str()
                        .ok_or(CoreError::Refused("invalid_command_handle"))?;
                    suggest_wait(&mut status, reference)?;
                }
                status
            } else if v["settled"]==true { v } else {return Err(CoreError::Refused("command_outcome_unknown"));};
            return Ok((i,mode,Vec::new(),Some(value),PathBuf::new(), checkout));
        }
        let scopes=store.write(|db|{
            if n=="command_run" {if i.role!="worker"||i.profile.as_deref()==Some("worker-senior-consultant"){return Err(CoreError::Refused("worker_required"));}
                if let Some(a)=i.assignment.as_deref(){waits::check_mutation_tx(db,&i.task,a)?;}
            }
            if scoped {
                return scoped_authority(db, &i, &root_for_auth);
            }
            let raw:Option<String>=db.query_row("SELECT scope_json FROM runtime_nodes WHERE task_id=? AND assignment_ref=?",(&i.task,&i.assignment),|r|r.get(0)).optional()?;
            let scopes=policy::effective_scope_tx(db,&i.task,i.assignment.as_deref(),raw.as_deref().unwrap_or("[]"))?;
            if n=="command_run"&&!crate::native_engine_policy::read_only(&i){
                writable(db,&i,None)?;
            }
            Ok(scopes)
        })?;
        let dir=store.key().directory().join(&i.task).join(".native-output");
        cortex_core::store::locks::private_directory(&store.key().directory().join(&i.task),true)?;
        cortex_core::store::locks::private_directory(&dir,true)?;
        Ok((i,mode,scopes,None,dir,checkout))
    })?).await?;
    if let Some(v) = saved {
        // Old output-driven annotations must not resume a host effect after upgrade.
        if !scoped
            && !linked
            && eligible_prestart_receipt(&v)
            && v["rerouted_to"]["note"]["reason"] == "sandbox_unavailable"
            && v["rerouted_to"]["args"].is_object()
        {
            return reroute(
                executor,
                credential,
                root,
                permissions,
                protected_roots,
                running,
                v["rerouted_to"]["args"].clone(),
                v["rerouted_to"]["note"].clone(),
            )
            .await;
        }
        return Ok(crate::native_sources::reply(v));
    }
    if name == "project_git" && args["kind"] == crate::native_branch_release::KIND {
        return crate::native_branch_release::execute(
            &executor,
            &credential,
            &i,
            &mode,
            &root,
            checkout.as_ref(),
            &args,
        )
        .await;
    }
    let readonly = crate::native_engine_policy::read_only(&i);
    let mut argv: Vec<String> = if name == "project_git" {
        project_git_argv(&args)?
    } else {
        serde_json::from_value(args["argv"].clone())?
    };
    if name == "command_run" && long_sleep(&argv) {
        return Err(CoreError::Refused("long_sleep_command_refused"));
    }
    // The host cannot start a nested unprivileged sandbox (observed at service start):
    // an explicit bubblewrap or unshare command is owned by runtime verification, so no
    // worker turn is spent discovering the denial.
    if name == "command_run"
        && crate::native_preflight::nested_sandbox_denied()
        && needs_nested_sandbox(&argv)
    {
        return Err(CoreError::Refused("nested_sandbox_unavailable"));
    }
    if crate::native_command_credential::request(&argv)?.is_some() {
        return Err(CoreError::Refused("command_credential_requires_outside"));
    }
    let git_permit = if name == "project_git" {
        Some(
            crate::native_resources::channel(
                &executor,
                &credential,
                &i,
                &mode,
                crate::native_resources::Work::Light,
            )
            .await?,
        )
    } else {
        None
    };
    if name == "project_git" {
        let mut probe = Command::new("/usr/bin/git");
        probe
            .args([
                "config",
                "--null",
                "--includes",
                "--name-only",
                "--get-regexp",
                r"^filter\.",
            ])
            .current_dir(&root)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", "/nonexistent")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .stdin(Stdio::null())
            .kill_on_drop(true);
        let out = tokio::time::timeout(Duration::from_secs(5), probe.output())
            .await
            .map_err(|_| CoreError::Refused("git_filter_probe_timeout"))??;
        if !matches!(out.status.code(), Some(0 | 1))
            || out.stdout.len() > 65536
            || !out.stderr.is_empty()
        {
            return Err(CoreError::Refused("git_filter_probe_failed"));
        }
        let mut extra = vec![
            "-c".to_owned(),
            "core.hooksPath=/dev/null".into(),
            "-c".into(),
            "core.untrackedCache=false".into(),
        ];
        let names = String::from_utf8(out.stdout)
            .map_err(|_| CoreError::Refused("git_filter_probe_failed"))?;
        let drivers = names
            .split('\0')
            .filter_map(|s| s.rsplit_once('.').map(|(s, _)| s))
            .collect::<std::collections::BTreeSet<_>>();
        for driver in drivers {
            for (key, value) in [
                ("clean", ""),
                ("smudge", ""),
                ("process", ""),
                ("required", "false"),
            ] {
                extra.extend(["-c".to_owned(), format!("{driver}.{key}={value}")]);
            }
        }
        argv.splice(1..1, extra);
    }
    let cwd = args["cwd"]
        .as_str()
        .map(PathBuf::from)
        .unwrap_or(root.clone());
    // Access mode selects outside-cwd availability, not write authority.
    // Scope and path protections are checked before looking up outside paths.
    if !cwd.is_absolute()
        || cwd
            .components()
            .any(|p| matches!(p, std::path::Component::ParentDir))
    {
        return Err(CoreError::Refused("invalid_cwd"));
    }
    if let Ok(relative) = cwd.strip_prefix(&root) {
        if cwd != root {
            safe(relative.to_str().ok_or(CoreError::Refused("invalid_cwd"))?)?;
        }
    } else if (linked && mode != "auto") || scoped {
        return Err(CoreError::Refused(if linked {
            "worktree_command_cwd_refused"
        } else {
            "scoped_command_cwd_refused"
        }));
    } else if mode != "auto"
        && (mode == "guarded"
            || crate::native_access::protected(&cwd)
            || crate::native_command_live::policy::protected_target(&root, &cwd)
            || crate::native_command_sandbox::policy::protected_target(&root, &cwd)
            || protected_roots.iter().any(|path| {
                path.canonicalize()
                    .map(|p| cwd.starts_with(p))
                    .unwrap_or(true)
            }))
    {
        return Err(CoreError::Refused("outside_cwd_denied"));
    }
    if cwd
        .canonicalize()
        .map_err(|_| CoreError::Refused("invalid_cwd"))?
        != cwd
        || !cwd.is_dir()
    {
        return Err(CoreError::Refused("invalid_cwd"));
    }
    // An exact rerun of a passing test or check at the same project digest returns the
    // earlier receipt instead of running again (`check_reuse`).
    if name == "command_run" {
        let key = args["request_key"].as_str().unwrap_or_default();
        if let Some(reused) =
            check_reuse::reuse(&executor, &credential, &i, &root, &cwd, &argv, key).await?
        {
            return Ok(crate::native_sources::reply(reused));
        }
    }
    if name == "project_git" && args["kind"] == "diff" {
        if let Ok(Some(empty_tree)) = crate::native_effects::unborn_diff_base(&cwd).await {
            // The final arguments for a diff are always the baseline and "--".
            let baseline = argv.len() - 2;
            argv[baseline] = empty_tree;
        }
    }
    // A writing worker's sudo, pkexec or doas cannot work in the sandbox: the runtime
    // runs it on the host at once. Read-only roles are never rerouted (they stay in
    // their read-only sandbox, where the privileged program fails).
    if linked && mode != "auto" && privileged(&argv) {
        return Err(CoreError::Refused("worktree_host_effect_unavailable"));
    }
    if scoped && privileged(&argv) {
        return Err(CoreError::Refused("managed_codex_host_command_refused"));
    }
    if name == "command_run" && mode != "auto" && !readonly && privileged(&argv) {
        let (outside, note) = reroute_request(&args, &argv, &cwd, "privilege", None)?;
        return reroute(
            executor,
            credential,
            root,
            permissions,
            protected_roots,
            running,
            outside,
            note,
        )
        .await;
    }
    let host_route = (
        executor.clone(),
        credential.clone(),
        root.clone(),
        permissions.clone(),
        protected_roots.clone(),
        running.clone(),
        cwd.clone(),
    );
    let is_delete = name == "command_run" && deletion(&argv);
    if is_delete && readonly && mode != "auto" {
        return Err(CoreError::Refused("readonly_delete_refused"));
    }
    // Auto runs deletions without an owner card.
    if is_delete && mode != "auto" {
        let c = credential.clone();
        let task = i.task.clone();
        let (session, ru) = recv(executor.read(move |db| {
            let session = db.query_row("SELECT session_id FROM acp_host_sessions WHERE task_id=? AND json_extract(client_info,'$.name')='cortex-rust-acp'", [&task], |r| r.get::<_, String>(0)).optional()?;
            let ru = cortex_core::lifecycle::domain::task_language_tx(db, &task)? == "ru";
            Ok((session, ru))
        })?).await?;
        let title = if ru {
            "Удалить данные проекта"
        } else {
            "Delete project data"
        };
        let request = json!({"toolCall":{"toolCallId":args["request_key"],"title":title,"kind":"execute","rawInput":args},
            "options":cortex_engine::permission::one_shot_options(ru)});
        let asked = std::time::Instant::now();
        let allowed = match (permissions.clone(), session) {
            (Some(p), Some(s)) => {
                matches!(p.decide(&s,&request).await,Ok(PermissionDecision::Selected(id)) if id=="allow")
            }
            _ => false,
        };
        phases.insert(
            "permission_ms".into(),
            json!(asked.elapsed().as_millis() as u64),
        );
        if !allowed {
            let h = hash.clone();
            let n = name.clone();
            let a = args.clone();
            recv(executor.write(move|db|{let i=channels::authenticate(db,&c.channel_id,c.secret(),true)?;
                db.execute("INSERT INTO runtime_requests VALUES (?,?,?,?,?,?)",(&i.task,a["request_key"].as_str(),&c.channel_id,n,h,json!({"complete":false,"settled":true,"exit_code":null,"failure":"deletion_not_confirmed"}).to_string()))?;Ok(())})?).await?;
            return Err(CoreError::Refused("deletion_not_confirmed"));
        }
    }
    // Auto takes the owner-authorized host route for ordinary unscoped
    // commands. A plan node declared read-only keeps its sandbox.
    if name == "command_run" && mode == "auto" && !scoped && !i.read_only {
        let (outside, note) = reroute_request(&args, &argv, &cwd, "auto_host", None)?;
        return reroute(
            executor,
            credential,
            root,
            permissions,
            protected_roots,
            running,
            outside,
            note,
        )
        .await;
    }
    // Landlock leaves a writer's whole checkout writable, including the live store
    // files beside it: the same argv seal as the host route applies.
    if name == "command_run" && mode != "auto" && seals_live_store(&argv) {
        return Err(CoreError::Refused("cortex_live_store"));
    }
    let wire_cancel = cortex_engine::broker::command_cancellation();
    let reference = new_command_reference()?;
    // A worker's command still queued for launch admission when its call's launch budget
    // is nearly spent is parked (see `park_queued`): the call answers "queued, will run".
    let park = wire_cancel
        .clone()
        .filter(|_| name == "command_run" && i.assignment.is_some())
        .map(|request| Arc::new(Park::new(request)));
    let parking = park.as_ref().map(|park| ParkContext {
        park: park.clone(),
        executor: executor.clone(),
        credential: credential.clone(),
        running: running.clone(),
        identity: i.clone(),
        key: args["request_key"].as_str().unwrap_or_default().to_owned(),
        argv: args["argv"].clone(),
        hash: hash.clone(),
        reference: reference.clone(),
        suggest_wait: matches!(i.stage.as_deref(), Some("execution" | "review")),
    });
    let tail_park = park;
    let tail_reference = reference;
    let tail = async move {
        phases.insert(
            "prepare_ms".into(),
            json!(call_started.elapsed().as_millis() as u64),
        );
        let admission_started = std::time::Instant::now();
        let (permit, fence) = match git_permit {
            Some(permit) => (permit, None),
            None => {
                let fence = crate::native_resources::CommandFence::capture(
                    &executor,
                    &credential,
                    &i,
                    &mode,
                )
                .await?;
                let placement = tokio::task::spawn_blocking(|| {
                    crate::native_command_scope::Placement::select(true)
                })
                .await
                .map_err(|_| CoreError::Refused("command_placement_unavailable"))?;
                let permit = crate::native_resources::command_channel(
                    &executor,
                    &i,
                    &argv,
                    &placement,
                    None,
                    wire_cancel.clone(),
                    tail_park
                        .as_ref()
                        .map(|park| (park.cancel.subscribe(), park.origin.clone())),
                    || fence.check(&executor, &credential),
                )
                .await?;
                (permit, Some(fence))
            }
        };
        phases.insert(
            "admission_ms".into(),
            json!(admission_started.elapsed().as_millis() as u64),
        );
        let reference = tail_reference;
        let id = format!("lo_{}", &crate::native_effects::identity()?[..12]);
        let file = format!("{id}.bin");
        let out = create_command_output(&output_dir, &file)?;
        let profile = if linked {
            crate::native_command_sandbox::WORKTREE_READ_ONLY
        } else if scoped {
            crate::native_command_sandbox::CODEX_SCRATCH
        } else if name == "project_git" {
            "git_context"
        } else if readonly {
            "read_only"
        } else if mode == "guarded" {
            "guarded"
        } else {
            "development"
        };
        // The managed and linked read-only profiles execute at the real checkout
        // with private output directories, so their project inputs can be bound.
        let checks_work = name == "command_run"
            && cortex_core::lifecycle::completion::observes_check_revision(&argv);
        let writes = if !linked && !scoped && !readonly && name == "command_run" {
            vec![root.clone()]
        } else {
            Vec::new()
        };
        let task = i.task.clone();
        let denied = recv(executor.read(move |db| denials(db, &task))?).await?;
        let c = credential.clone();
        let a = args.clone();
        let n = name.clone();
        let h = hash.clone();
        let r = reference.clone();
        let mode_copy = mode.clone();
        let denied_copy = denied.clone();
        let expected = i.clone();
        let command_authority = scoped.then(|| crate::native_command_handles::ScopedAuthority {
            identity: i.clone(),
            root: root.clone(),
            scopes: scopes.clone(),
        });
        let start_authority = command_authority.clone();
        let started_checkout = checkout.clone();
        let started_cwd = cwd.clone();
        let _flight = Flight::new(&reference);
        // Serialize the intent with parking. Once committed, a later memory
        // wait can park this same receipt until the supervisor's final gate.
        let mut state = match &tail_park {
            Some(park) => {
                let state = park.state.lock().await;
                if *park.cancel.borrow() {
                    return Err(CoreError::Refused(requested_stop(&park.origin).code()));
                }
                Some(state)
            }
            None => None,
        };
        let parked = state.as_deref() == Some(&ParkState::Parked);
        let initial_fence = fence.clone();
        let work_set = recv(executor.write(move |db| {
            if let Some(fence) = initial_fence {
                fence.check_tx(db, &c)?;
            }
            let i = expected;
            let current = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
            if current != i
                || access::current(db, &i.task)? != mode_copy
                || denials(db, &i.task)? != denied_copy
            {
                return Err(CoreError::Refused("channel_or_access_changed"));
            }
            if let Some(assignment) = i.assignment.as_deref() {
                waits::check_mutation_tx(db, &i.task, assignment)?;
            }
            if let Some(authority) = &start_authority {
                authority.check(db, &current)?;
            } else if n == "command_run" && !readonly {
                writable(db, &i, None)?;
            }
            crate::native_workflow_dispatch::require_current(db, &i.task, &a["argv"], None)?;
            let mut intent = json!({"complete":false,"tool_call_ref":r,"argv":a["argv"]});
            if let Some(binding) = &started_checkout {
                intent["checkout"] = binding.clone();
                intent["cwd"] = json!(&started_cwd);
            }
            write_intent_tx(
                db,
                parked,
                &i.task,
                a["request_key"].as_str().unwrap_or_default(),
                &c.channel_id,
                &n,
                &h,
                &intent,
            )?;
            lifecycle::event_tx(db, &i.task, "NATIVE_COMMAND_STARTED", {
                let mut event = json!({"ref":r,"channel_id":c.channel_id,"argv":a["argv"]});
                if let Some(checkout) = &started_checkout {
                    event["checkout"] = checkout.clone();
                    event["cwd"] = json!(started_cwd);
                }
                event
            })?;
            crate::owner_command_output::coordinator_marker(
                db,
                &i.task,
                &c.channel_id,
                &r,
                "in_progress",
            )?;
            // Taken with the start record, so it names exactly the writes before it.
            if !checks_work {
                return Ok(None);
            }
            lifecycle::worker_checks::work_set_tx(db, &i.task, i.assignment.as_deref(), &scopes)
        })?)
        .await?;
        if let Some(state) = state.as_deref_mut() {
            if !parked {
                *state = ParkState::Preparing;
            }
        }
        drop(state);
        if name == "command_run" || linked {
            drop(out);
            let (args_copy, argv_copy) = (args.clone(), argv.clone());
            let mut protected = output_dir
                .parent()
                .and_then(|p| p.parent())
                .map(PathBuf::from)
                .into_iter()
                .collect::<Vec<_>>();
            // Inside the checkout only the owner's explicit write denials narrow a
            // writer's Landlock grant (see native_sandbox); other protected roots there
            // keep the gateway's checks.
            protected.extend(
                protected_roots
                    .into_iter()
                    .filter(|p| !p.starts_with(&root)),
            );
            protected.extend(denied.iter().map(|p| root.join(p)));
            let reply = crate::native_command_handles::execute(
                executor,
                credential,
                running,
                i,
                root,
                cwd,
                argv,
                mode,
                readonly,
                denied,
                writes,
                protected,
                output_dir,
                file,
                id,
                reference.clone(),
                args,
                profile.to_owned(),
                command_authority,
                name.clone(),
                checkout.clone(),
                work_set,
                permit,
                fence,
                wire_cancel,
                tail_park,
                phases,
            )
            .await;
            // Never inspect a command reply's output or exit status for routing.
            // The private supervisor handshake and a durably settled receipt must
            // both prove a launcher failure before the payload could run.
            if scoped
                || linked
                || readonly
                || !matches!(
                    reply,
                    Err(CoreError::Refused("native_command_sandbox_unavailable"))
                )
            {
                return reply;
            }
            let (executor, credential, root, permissions, protected_roots, running, cwd) =
                host_route;
            let first = json!({"tool_call_ref":reference});
            let (outside, note) = reroute_request(
                &args_copy,
                &argv_copy,
                &cwd,
                "sandbox_unavailable",
                Some(first),
            )?;
            let key = args_copy["request_key"].as_str().unwrap_or_default();
            if !mark_rerouted(
                &executor,
                &credential,
                key,
                reference,
                json!({"args":outside,"note":note}),
            )
            .await?
            {
                return reply;
            }
            return reroute(
                executor,
                credential,
                root,
                permissions,
                protected_roots,
                running,
                outside,
                note,
            )
            .await;
        }
        let (cancel, mut cancelled) = watch::channel(false);
        let (done, finished) = watch::channel(false);
        let stop_origin = crate::native_owner_controls::StopOrigin::default();
        running.lock().await.insert(
            reference.clone(),
            crate::native_owner_controls::RunningCommand {
                task: i.task.clone(),
                channel: credential.channel_id.clone(),
                cancel: cancel.clone(),
                done: finished,
                origin: stop_origin.clone(),
            },
        );
        // This role-gated observation is not a command_run or verifier receipt.
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .current_dir(&cwd)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", "/nonexistent")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .process_group(0);
        let output = Arc::new(Mutex::new(out));
        let result=async{
            let mut child=cmd.spawn()?;let pid=child.id().unwrap();let mut group=Group(Some(pid));retain_process(&executor,&i.task,&reference,pid).await?;let mut out=tokio::spawn(drain(child.stdout.take().unwrap(),output.clone()));let mut err=tokio::spawn(drain(child.stderr.take().unwrap(),output.clone()));
            let deadline=tokio::time::sleep(Duration::from_secs(args["timeout_seconds"].as_u64().unwrap_or(crate::native_command_handles::DEFAULT_COMMAND_TIMEOUT_SECONDS)));tokio::pin!(deadline);
            let mut failure=None;let code=loop {
                tokio::select!{
                    status=child.wait()=>break status?.code(),
                    _=&mut deadline=>{failure=Some("timeout");break None;},
                    _=cancelled.changed()=>{if *cancelled.borrow(){failure=Some(requested_stop(&stop_origin).code());break None;}},
                    _=tokio::time::sleep(Duration::from_millis(250))=>{
                        let c=credential.clone();let expected=mode.clone();let denied=denied.clone();let valid=recv(executor.write(move|db|{
                            let i=channels::authenticate(db,&c.channel_id,c.secret(),true)?;
                            // A new denial stops a running writer; a lifted one (fewer denials) does not.
                            if !readonly && (access::current(db,&i.task)?!=expected || denials(db,&i.task)?.iter().any(|p|!denied.contains(p))){return Err(CoreError::Refused("access_changed"));}
                            if !readonly {writable(db,&i,None)?;} Ok(())
                        })?).await;
                        if let Err(error) = valid {failure=Some(StopReason::revoked(&error).code());break None;}
                    }
                }
            };
            group.kill();let _=child.wait().await;
            let drained=tokio::time::timeout(Duration::from_secs(2),async{(&mut out).await.map_err(|_|CoreError::Refused("output_lost"))??;(&mut err).await.map_err(|_|CoreError::Refused("output_lost"))??;Ok::<_,CoreError>(())}).await;
            if !matches!(drained,Ok(Ok(()))){out.abort();err.abort();failure=Some("output_incomplete");}
            Ok::<_,CoreError>((code,failure))
        }.await;
        let result=async {
        output.lock().await.sync_all()?;
        let (code,failure)=result.unwrap_or((None,Some("spawn_or_capture_failed")));
        let mut retained=File::open(output_dir.join(&file))?;let fingerprints=crate::native_output_index::fingerprint(&mut retained)?;let size=fingerprints.size;
        retained.seek(SeekFrom::Start(0))?;let mut prefix=Vec::new();retained.take(65536).read_to_end(&mut prefix)?;
        let inline=String::from_utf8_lossy(&prefix).into_owned();
        let value=json!({"revision_digest":null,"tool_call_ref":reference,"argv":argv,"cwd":cwd,"profile":profile,"access_mode":mode,"exit_code":code,
            "complete":failure.is_none()&&code.is_some(),"settled":true,"failure":failure,"output":inline,"output_truncated":size>65536,"byte_count":size,"large_output_id":id});
        let c=credential.clone();let v=value.clone();let n=name;let task=i.task;let key=args["request_key"].as_str().unwrap().to_owned();
        let recorded=recv(executor.write(move|db|{
            db.execute("INSERT INTO large_outputs VALUES (?,?,?,'terminal',?,?,?,?,?,NULL,?,?)",
                rusqlite::params![id,task,c.channel_id,fingerprints.sha256,file,size as i64,0,code,failure,cortex_core::now()])?;
            fingerprints.persist(db, &id)?;
            db.execute("UPDATE runtime_requests SET result_json=? WHERE task_id=? AND actor=? AND request_key=? AND operation=?",
                (v.to_string(),&task,&c.channel_id,key,n))?;
            let mut observation=v.clone();observation.as_object_mut().unwrap().remove("output");
            // `project_git` only reads status or a diff: it changes no deliverable file.
            crate::native_change_set::add(&mut observation,&crate::native_change_set::unchanged("read_only"));
            lifecycle::event_tx(db,&task,"NATIVE_COMMAND_FINISHED",json!({"receipt":{"tool_call_ref":v["tool_call_ref"],"argv":v["argv"],"observation":observation}}))?;Ok(())
        })?).await;
        recorded?;
        Ok(crate::native_sources::reply(value))
        }.await;
        done.send_replace(true);
        running.lock().await.remove(&reference);
        result
    };
    match parking {
        Some(context) => park_queued(context, tail).await,
        None => tail.await,
    }
}

#[cfg(test)]
mod reroute_tests {
    use super::{
        administrative, eligible_prestart_receipt, long_sleep, privileged, reroute_request,
    };
    use crate::native_command_handles::PRESTART_LAUNCHER_FAILURE;
    use serde_json::json;

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| (*w).to_owned()).collect()
    }

    #[test]
    fn privileged_programs_are_found_past_wrappers_and_in_shell_scripts() {
        for yes in [
            &["sudo", "apt-get", "install", "make"][..],
            &["/usr/bin/sudo", "-n", "true"],
            &["pkexec", "true"],
            &["env", "LANG=C", "sudo", "true"],
            &["timeout", "30", "sudo", "true"],
            &["sh", "-c", "make && sudo make install"],
            &["bash", "-lc", "if true; then sudo -v; fi"],
            &["sh", "-c", "echo $(sudo cat /etc/shadow)"],
            &["sh", "-c", "FOO=1 doas true"],
        ] {
            assert!(privileged(&argv(yes)), "{yes:?}");
        }
        for no in [
            &["make", "install"][..],
            &["echo", "sudo"],
            &["sh", "-c", "echo sudo is not run"],
            &["grep", "-r", "sudo", "."],
            &["cargo", "test", "--", "sudo"],
        ] {
            assert!(!privileged(&argv(no)), "{no:?}");
        }
    }

    #[test]
    fn long_sleeps_are_found_directly_past_wrappers_and_in_shell_scripts() {
        for yes in [
            &["sleep", "280"][..],
            &["/bin/sleep", "5m"],
            &["sleep", "1m", "30s"],
            &["sleep", "infinity"],
            &["timeout", "900", "sleep", "840"],
            &["bash", "-c", "sleep 280"],
            &["bash", "-lc", "cd work && sleep 120; tail -n 5 run.log"],
            &["sh", "-c", "tail run.log\nsleep 61"],
            &["sh", "-c", "until false; do sleep 90; done"],
        ] {
            assert!(long_sleep(&argv(yes)), "{yes:?}");
        }
        for no in [
            &["sleep", "5"][..],
            &["sleep", "60"],
            &["sleep", "0.1"],
            &["sh", "-c", "while [ ! -f ready ]; do sleep 0.1; done"],
            &["echo", "sleep", "280"],
            &["grep", "-r", "sleep 280", "."],
            &["sh", "-c", "echo 'sleep 280'"],
            &["cargo", "test", "--", "sleep"],
        ] {
            assert!(!long_sleep(&argv(no)), "{no:?}");
        }
    }

    #[test]
    fn nested_sandbox_programs_are_found_in_command_position_only() {
        use super::needs_nested_sandbox;
        for yes in [
            &["bwrap", "--unshare-user", "--", "true"][..],
            &["/usr/bin/bwrap", "--ro-bind", "/", "/", "true"],
            &["env", "A=1", "unshare", "-r", "true"],
            &["timeout", "30", "bwrap", "true"],
            &["sh", "-c", "cd work && bwrap --unshare-user -- true"],
        ] {
            assert!(needs_nested_sandbox(&argv(yes)), "{yes:?}");
        }
        for no in [
            &["which", "bwrap"][..],
            &["grep", "-r", "bwrap", "."],
            &["cargo", "test"],
            &["sh", "-c", "echo bwrap"],
        ] {
            assert!(!needs_nested_sandbox(&argv(no)), "{no:?}");
        }
    }

    #[test]
    fn administrative_commands_require_consent_for_privileged_host_access() {
        assert!(administrative(&argv(&["docker", "run", "alpine"])));
        assert!(administrative(&argv(&["timeout", "30", "docker", "ps"])));
        assert!(administrative(&argv(&["docker", "ps"])));
        assert!(administrative(&argv(&[
            "systemd-run",
            "--unit",
            "x",
            "true"
        ])));
        assert!(administrative(&argv(&[
            "systemctl",
            "restart",
            "cortex-workspace"
        ])));
        assert!(administrative(&argv(&[
            "sh",
            "-c",
            "docker exec c sh -c true"
        ])));
        assert!(!administrative(&argv(&["docker", "--version"])));
        assert!(!administrative(&argv(&["docker", "--help"])));
        assert!(!administrative(&argv(&[
            "echo",
            "bash",
            "-c",
            "docker run image"
        ])));
        assert!(!administrative(&argv(&[
            "bash",
            "-c",
            "echo ok",
            "ignored",
            "docker run image"
        ])));
        assert!(!administrative(&argv(&[
            "systemctl",
            "status",
            "cortex-workspace"
        ])));
        assert!(!administrative(&argv(&["echo", "docker"])));
    }

    #[test]
    fn only_trusted_prestart_launcher_evidence_allows_host_routing() {
        let mut receipt = json!({
            "settled": true, "complete": false, "launched": false,
            "failure": "command_not_started",
            "settlement_evidence": PRESTART_LAUNCHER_FAILURE,
        });
        assert!(eligible_prestart_receipt(&receipt));
        receipt["settlement_evidence"] = json!("payload_never_released");
        assert!(!eligible_prestart_receipt(&receipt));
        receipt["settlement_evidence"] = json!(PRESTART_LAUNCHER_FAILURE);
        receipt["settled"] = json!(false);
        assert!(!eligible_prestart_receipt(&receipt));
        for receipt in [
            json!({"settled":true,"complete":true,"exit_code":4,
                "nested_sandbox":{"code":"nested_sandbox_denied"},
                "sandbox_privilege":{"code":"privilege_refused_in_sandbox"}}),
            json!({"settled":true,"complete":false,"failure":"command_outcome_unknown"}),
        ] {
            assert!(!eligible_prestart_receipt(&receipt));
        }
    }

    #[test]
    fn a_rerouted_request_keeps_argv_cwd_and_timeout_under_a_derived_key() {
        let args = json!({"argv":["sudo","true"],"request_key":"k1"});
        let (outside, note) = reroute_request(
            &args,
            &argv(&["sudo", "true"]),
            std::path::Path::new("/p"),
            "privilege",
            None,
        )
        .unwrap();
        assert_eq!(
            outside,
            json!({"argv":["sudo","true"],"cwd":"/p","timeout_seconds":1200,"request_key":"k1.host"})
        );
        assert_eq!(note["from"], "command_run");
        assert_eq!(note["reason"], "privilege");
        assert_eq!(note["request_key"], "k1");
    }
}

/// Read-only Git argv for `project_git`: the same kinds for every role and engine.
/// Revisions never start with `-` and paths follow `--`, so no argument is an option.
fn project_git_argv(args: &Value) -> CoreResult<Vec<String>> {
    let bad = || CoreError::Refused("invalid_arguments");
    let text = |key: &str| -> CoreResult<Option<String>> {
        match args.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            _ => Err(bad()),
        }
    };
    let rev = text("rev")?;
    if let Some(r) = &rev {
        if r.is_empty()
            || r.len() > 256
            || r.starts_with('-')
            || r.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(bad());
        }
    }
    let path = text("path")?;
    if let Some(p) = &path {
        safe(p).map_err(|_| bad())?;
    }
    let max_count = match args.get("max_count") {
        None | Some(Value::Null) => 50,
        Some(v) => v
            .as_u64()
            .filter(|n| (1..=500).contains(n))
            .ok_or_else(bad)?,
    };
    let mut argv: Vec<String> = ["/usr/bin/git", "-c", "core.fsmonitor=false"]
        .into_iter()
        .map(String::from)
        .collect();
    let mut push = |items: &[&str]| argv.extend(items.iter().map(|s| (*s).to_owned()));
    match args["kind"].as_str() {
        Some("status") => push(&["status", "--short", "--ignore-submodules=dirty"]),
        Some("diff") => push(&[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--ignore-submodules=dirty",
            "--submodule=short",
            "HEAD",
            "--",
        ]),
        Some("log") => {
            push(&[
                "log",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--date=iso-strict",
                "--format=%H %an %ad%n    %s",
                &format!("--max-count={max_count}"),
            ]);
            push(&[rev.as_deref().unwrap_or("HEAD"), "--"]);
            if let Some(p) = &path {
                push(&[p]);
            }
        }
        Some("show") => {
            push(&[
                "show",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--stat",
                "--patch",
            ]);
            push(&[rev.as_deref().unwrap_or("HEAD"), "--"]);
            if let Some(p) = &path {
                push(&[p]);
            }
        }
        Some("cat_file") => {
            let (r, p) = rev.as_deref().zip(path.as_deref()).ok_or_else(bad)?;
            push(&["cat-file", "-p", &format!("{r}:{p}")]);
        }
        Some("blame") => {
            let p = path.as_deref().ok_or_else(bad)?;
            push(&["blame", "--no-progress"]);
            if let Some(r) = &rev {
                push(&[r]);
            }
            push(&["--", p]);
        }
        Some("ls_files") => {
            push(&["ls-files", "--"]);
            if let Some(p) = &path {
                push(&[p]);
            }
        }
        _ => return Err(bad()),
    }
    Ok(argv)
}

#[cfg(test)]
mod project_git_tests {
    use super::project_git_argv;
    use serde_json::json;

    #[test]
    fn every_kind_is_read_only_option_free_and_engine_independent() {
        for (args, word) in [
            (json!({"kind":"status"}), "status"),
            (json!({"kind":"diff"}), "diff"),
            (
                json!({"kind":"log","rev":"main..HEAD","path":"src/a.rs","max_count":3}),
                "log",
            ),
            (json!({"kind":"show"}), "show"),
            (
                json!({"kind":"cat_file","rev":"HEAD~1","path":"src/a.rs"}),
                "cat-file",
            ),
            (json!({"kind":"blame","path":"src/a.rs"}), "blame"),
            (json!({"kind":"ls_files"}), "ls-files"),
        ] {
            let argv = project_git_argv(&args).unwrap();
            assert_eq!(argv[0], "/usr/bin/git");
            assert!(argv.iter().any(|a| a == word), "{argv:?}");
            for banned in ["commit", "push", "checkout", "reset", "--output", "-o"] {
                assert!(
                    !argv
                        .iter()
                        .any(|a| a == banned || a.starts_with("--output")),
                    "{argv:?}"
                );
            }
        }
        let log =
            project_git_argv(&json!({"kind":"log","rev":"main..HEAD","path":"x/y","max_count":3}))
                .unwrap();
        assert_eq!(&log[log.len() - 3..], ["main..HEAD", "--", "x/y"]);
        assert!(log.contains(&"--max-count=3".to_owned()));
    }

    #[test]
    fn hostile_arguments_are_refused() {
        for args in [
            json!({"kind":"log","rev":"--output=/tmp/x"}),
            json!({"kind":"log","rev":"a b"}),
            json!({"kind":"show","path":"../x"}),
            json!({"kind":"show","path":"/etc/passwd"}),
            json!({"kind":"show","path":".git/config"}),
            json!({"kind":"cat_file","rev":"HEAD"}),
            json!({"kind":"blame"}),
            json!({"kind":"log","max_count":0}),
            json!({"kind":"push"}),
        ] {
            assert!(project_git_argv(&args).is_err(), "{args}");
        }
    }
}

/// The owner's ssh-agent socket: the inherited `SSH_AUTH_SOCK` when it is a live socket,
/// otherwise the first well-known user-session location that is one.
fn host_ssh_agent() -> Option<PathBuf> {
    use std::os::unix::fs::FileTypeExt;
    let is_socket = |p: &Path| std::fs::metadata(p).is_ok_and(|m| m.file_type().is_socket());
    if let Some(p) = std::env::var_os("SSH_AUTH_SOCK").map(PathBuf::from) {
        if is_socket(&p) {
            return Some(p);
        }
    }
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            // SAFETY: getuid has no preconditions.
            Some(PathBuf::from(format!("/run/user/{}", unsafe {
                libc::getuid()
            })))
        })?;
    [
        "ssh-agent.socket",
        "openssh_agent",
        "keyring/ssh",
        "gcr/ssh",
        "gnupg/S.gpg-agent.ssh",
    ]
    .iter()
    .map(|n| runtime.join(n))
    .find(|p| is_socket(p))
}
#[cfg(test)]
mod deletion_recognizer_tests {
    use super::{deletion, seals_live_store};
    fn d(a: &[&str]) -> bool {
        deletion(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }
    #[test]
    fn local_deletions_are_recognised() {
        assert!(d(&["rm", "-rf", "x"]));
        assert!(d(&["/bin/rm", "x"]));
        assert!(d(&["env", "A=1", "nice", "rmdir", "x"]));
        assert!(d(&["find", ".", "-delete"]));
        assert!(d(&["rsync", "--delete", "a", "b"]));
        assert!(d(&["git", "clean", "-fd"]));
        assert!(d(&["git", "-C", "x", "rm", "f"]));
        assert!(d(&[
            "bash",
            "-lc",
            "set -eu\ncleanup() {\n  rm -rf -- \"$d\"\n}\ntrap cleanup EXIT"
        ]));
        assert!(d(&["sh", "-c", "echo a && rm x"]));
        assert!(d(&["docker", "exec", "c", "sh", "-c", "rm /tmp/x"]));
    }
    #[test]
    fn remote_sql_and_interpreter_text_is_not_a_local_deletion() {
        assert!(!d(&["ssh", "host", "rm -rf /srv/x"]));
        assert!(!d(&[
            "bash",
            "-c",
            "ssh host 'rm -rf /x; unlink y' | mariadb db"
        ]));
        assert!(!d(&[
            "bash",
            "-c",
            "mysqldump db | ssh host \"mariadb -e 'DELETE FROM t'; rm /tmp/a\""
        ]));
        assert!(!d(&["mariadb", "-e", "DELETE FROM t; -- rm x"]));
        assert!(!d(&[
            "python3",
            "-c",
            "import os\nos.unlink('x')\nsubprocess.run(['rm','y'])"
        ]));
        assert!(!d(&["node", "-e", "fs.rmSync('x'); // rm"]));
        assert!(!d(&[
            "bash",
            "-c",
            "cat <<'EOF' | python3\nos.unlink(x)\nrm y\nEOF\necho done"
        ]));
        assert!(!d(&["echo", "rm", "unlink"]));
        assert!(!d(&["grep", "-r", "rm -rf", "."]));
    }
    #[test]
    fn a_deletion_after_a_here_document_is_still_recognised() {
        assert!(d(&["bash", "-c", "cat <<EOF\nhi\nEOF\nrm x"]));
    }

    #[test]
    fn direct_store_writers_are_sealed_before_launch() {
        for argv in [
            vec![
                "sqlite3",
                "/work/.cortex/cortex.sqlite3",
                "UPDATE t SET x=1",
            ],
            vec!["cp", "replacement", "/work/.cortex-dev/cortex.sqlite3-wal"],
            vec!["mv", "replacement", "/work/.cortex/cortex.sqlite3-shm"],
        ] {
            assert!(seals_live_store(
                &argv.into_iter().map(str::to_owned).collect::<Vec<_>>()
            ));
        }
    }
}
