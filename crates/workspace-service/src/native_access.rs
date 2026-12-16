//! Outside effects require a live writing channel and durable one-shot identity.
//! These are unsandboxed owner-policy routes; they do not retry a started payload.
use crate::native_sessions::ClientPermissions;
use cortex_core::{
    access,
    channels::{self, Credential, Identity},
    lifecycle::{self, waits},
    store::executor::StoreExecutor,
    CoreError, CoreResult,
};
use rusqlite::OptionalExtension;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

pub(super) fn supports(name: &str) -> bool {
    matches!(name, "outside_command" | "outside_write")
}
fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
async fn recv<T>(r: tokio::sync::oneshot::Receiver<CoreResult<T>>) -> CoreResult<T> {
    r.await
        .map_err(|_| CoreError::Refused("native_host_closed"))?
}
fn writer(db: &rusqlite::Transaction<'_>, c: &Credential) -> CoreResult<Identity> {
    writer_for_command(db, c, None)
}
fn writer_for_command(
    db: &rusqlite::Transaction<'_>,
    c: &Credential,
    released: Option<&str>,
) -> CoreResult<Identity> {
    let i = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
    if crate::native_engine_policy::read_only(&i) {
        return Err(CoreError::Refused("writing_worker_required"));
    }
    let assignment = i
        .assignment
        .as_deref()
        .ok_or(CoreError::Refused("writing_worker_required"))?;
    let scope: String = db.query_row(
        "SELECT scope_json FROM runtime_nodes WHERE task_id=? AND assignment_ref=?",
        (&i.task, assignment),
        |r| r.get(0),
    )?;
    if serde_json::from_str::<Vec<String>>(&scope)?.is_empty() {
        return Err(CoreError::Refused("writing_scope_required"));
    }
    if let Some(reference) = released {
        waits::check_command_lease_tx(db, &i.task, assignment, reference)?;
    } else {
        waits::check_mutation_tx(db, &i.task, assignment)?;
    }
    Ok(i)
}
/// Structured writes require an active writing assignment. Any authenticated task
/// role may request the host command route under the task's current access mode.
fn actor(
    db: &rusqlite::Transaction<'_>,
    c: &Credential,
    write: bool,
) -> CoreResult<(Identity, bool)> {
    actor_for_command(db, c, write, None)
}
fn actor_for_command(
    db: &rusqlite::Transaction<'_>,
    c: &Credential,
    write: bool,
    released: Option<&str>,
) -> CoreResult<(Identity, bool)> {
    match writer_for_command(db, c, released) {
        Ok(i) => Ok((i, true)),
        Err(CoreError::Refused("writing_worker_required" | "writing_scope_required")) if !write => {
            let i = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
            Ok((i, false))
        }
        Err(e) => Err(e),
    }
}
/// An unsandboxed host process can write to the checkout on a read-only channel.
/// Capture its first pre-write observation before allowing the process to launch.
pub(super) async fn observe_before_outside_effect(
    executor: &StoreExecutor,
    credential: &Credential,
    root: &Path,
    session_bound: bool,
) -> CoreResult<()> {
    let c = credential.clone();
    let pending = recv(executor.read(move |db| {
        let i = channels::authenticate(db, &c.channel_id, c.secret(), session_bound)?;
        let (_, revision) = lifecycle::domain::task_tx(db, &i.task)?;
        Ok(
            lifecycle::completion::has_deferred_baseline(db, &i.task, revision)?
                .then_some((i.task, revision)),
        )
    })?)
    .await?;
    let Some((task, revision)) = pending else {
        return Ok(());
    };
    let mut snapshot = crate::native_effects::observe(root.to_owned()).await?;
    let root = root.to_owned();
    let c = credential.clone();
    recv(executor.write(move |db| {
        let i = channels::authenticate(db, &c.channel_id, c.secret(), session_bound)?;
        if i.task != task || lifecycle::domain::task_tx(db, &task)?.1 != revision {
            return Err(CoreError::Refused("native_state_changed"));
        }
        if lifecycle::completion::has_deferred_baseline(db, &task, revision)? {
            let mut receipt = json!({"cwd":root});
            cortex_core::workspace::worktrees::bind_outside_receipt(db, &task, &mut receipt)?;
            snapshot.checkout_evidence = receipt.get("checkout").is_some().then_some(receipt);
            lifecycle::completion::record_write_baseline_tx(db, &task, &snapshot)?;
        }
        Ok(())
    })?)
    .await
}

pub(super) fn still_confirmed(
    db: &rusqlite::Transaction<'_>,
    credential: &Credential,
    expected_mode: &str,
) -> CoreResult<()> {
    still_confirmed_running(db, credential, expected_mode, None)
}

pub(super) fn still_confirmed_running(
    db: &rusqlite::Transaction<'_>,
    credential: &Credential,
    expected_mode: &str,
    released: Option<&str>,
) -> CoreResult<()> {
    let (identity, _) = actor_for_command(db, credential, false, released)?;
    if access::current(db, &identity.task)? != expected_mode {
        return Err(CoreError::Refused("access_mode_changed"));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn monitor_outside_command(
    executor: Arc<StoreExecutor>,
    credential: Credential,
    running: crate::native_commands::Running,
    path: PathBuf,
    args: Value,
    mode: String,
    rerouted: Option<Value>,
    writing_assignment: bool,
    waiting: crate::native_commands::OutsideWait,
    task: String,
) -> CoreResult<Value> {
    let mut started = waiting
        .started
        .as_ref()
        .map(tokio::sync::watch::Sender::subscribe);
    let (cancel, cancelled) = tokio::sync::watch::channel(false);
    let stop_origin = crate::native_owner_controls::StopOrigin::default();
    let rule = waiting.rule.clone();
    let decider = waiting.decider.clone();
    let mut launched = false;
    let result = {
        let pending = crate::native_commands::outside_capture(
            executor.clone(),
            credential.clone(),
            running,
            path,
            &args,
            &mode,
            (cancelled, stop_origin.clone()),
            rerouted,
            writing_assignment,
            waiting,
            &mut launched,
        );
        tokio::pin!(pending);
        let authority = async {
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                let c = credential.clone();
                let expected = mode.clone();
                let reference = started
                    .as_mut()
                    .and_then(|watch| watch.borrow_and_update().clone());
                let authorized = match executor.write(move |db| {
                    still_confirmed_running(db, &c, &expected, reference.as_deref())
                }) {
                    Ok(reply) => recv(reply).await,
                    Err(error) => Err(error),
                };
                if let Err(error) = authorized {
                    crate::native_owner_controls::request_stop(
                        &cancel,
                        &stop_origin,
                        crate::native_command_supervisor::StopReason::revoked(&error),
                    );
                    break;
                }
            }
        };
        tokio::select! {
            result = &mut pending => result,
            _ = authority => pending.await,
        }
    };
    let error = match result {
        Ok(value) => return Ok(value),
        Err(error) => error,
    };
    let key = args["request_key"]
        .as_str()
        .ok_or(CoreError::Refused("invalid_request"))?
        .to_owned();
    let actor = credential.channel_id;
    if launched {
        // Keep the cause: a lost monitor used to drop it, which hid why a command outlived its attempt.
        eprintln!(
            "cortex: outside command monitor of {key} ended early: {}",
            error.code()
        );
        // The monitor failed but the process may still run: stop it and settle its receipt.
        let _ = crate::native_command_handles::conclude_after_monitor_loss(
            &executor, &task, &actor, &key,
        )
        .await;
    }
    let cause = match &error {
        CoreError::Io(_) => "outside_command_io_failed",
        CoreError::Sql(_) => "outside_command_store_failed",
        CoreError::Refused(code) => code,
        _ => "outside_command_preparation_failed",
    }
    .to_owned();
    recv(executor.write(move |db| {
        let retained = || {
            db.query_row(
            "SELECT result_json FROM runtime_requests WHERE task_id=? AND actor=? AND request_key=?
             AND operation='outside_command'",
            (&task, &actor, &key), |row| row.get::<_, String>(0),
        )
        };
        let receipt: Value = serde_json::from_str(&retained()?)?;
        if launched && receipt["handle"].is_object() && receipt["settled"] != true {
            // The supervisor can still finish and publish the exact outcome.
            // A failed observer must leave its handle available for attachment.
            return Err(CoreError::Refused("outside_outcome_unknown"));
        }
        let failure = if launched {
            "command_capture_failed"
        } else {
            "command_not_started"
        };
        let changed = crate::native_commands::settle_unrecorded_tx(
            db,
            &task,
            &actor,
            &key,
            receipt["tool_call_ref"].as_str(),
            failure,
            None,
            "outside_command_monitor",
            Some(&cause),
            &Value::Null,
        )?;
        if changed {
            lifecycle::event_tx(
                db,
                &task,
                "NATIVE_OUTSIDE_SETTLED",
                json!({"channel_id":actor,
                "operation":"outside_command","request_key":key,"mode":mode,
                "allowed":true,"rule":rule,"decider":decider}),
            )?;
        }
        let value: Value = serde_json::from_str(&retained()?)?;
        Ok(value["reply"]["structuredContent"]
            .as_object()
            .map(|_| value["reply"]["structuredContent"].clone())
            .unwrap_or(value))
    })?)
    .await
}

fn absolute(path: &Path) -> CoreResult<()> {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(CoreError::Refused("outside_path_must_be_absolute"));
    }
    Ok(())
}
pub(super) fn protected(path: &Path) -> bool {
    path.components().any(|c| {
        matches!(c, Component::Normal(s) if [
        ".git",".gitconfig",".git-credentials",".cortex",".cortex-dev",".codex",".claude",
        ".ssh",".gnupg",".paseo",".paseo-dev","cortex","cortex-dev","Paseo","Paseo-dev",
        ".cortex-dev-owner.json",".cortex-workspace-dev.json",
    ].iter().any(|p|s==*p))
    })
}
/// Reject symlink aliases rather than risk crossing the project/control-plane boundary.
fn target(root: &Path, args: &Value, write: bool) -> CoreResult<PathBuf> {
    let p = PathBuf::from(
        if write {
            args["path"].as_str()
        } else {
            args["cwd"].as_str()
        }
        .unwrap_or_else(|| root.to_str().unwrap()),
    );
    absolute(&p)?;
    // Live store writes are refused by the caller outside Auto.
    let mut at = PathBuf::from("/");
    for part in p.components().skip(1) {
        at.push(part.as_os_str());
        match at.symlink_metadata() {
            Ok(m) if m.file_type().is_symlink() => {
                return Err(CoreError::Refused("outside_symlink_refused"))
            }
            Ok(_) => {}
            Err(e) if write && at == p && e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(CoreError::Refused("outside_path_unavailable")),
        }
    }
    if write {
        if p.starts_with(root) {
            return Err(CoreError::Refused("outside_path_inside_project"));
        }
        if !p.parent().is_some_and(Path::is_dir) {
            return Err(CoreError::Refused("outside_parent_unavailable"));
        }
    } else if !p.is_dir() {
        return Err(CoreError::Refused("outside_cwd_unavailable"));
    }
    Ok(p)
}
#[allow(clippy::too_many_arguments)]
pub(super) async fn execute(
    executor: Arc<StoreExecutor>,
    credential: Credential,
    root: PathBuf,
    permissions: Option<Arc<dyn ClientPermissions>>,
    protected_roots: Vec<PathBuf>,
    running: crate::native_commands::Running,
    name: &str,
    args: Value,
    scoped: bool,
) -> CoreResult<Value> {
    execute_as(
        executor,
        credential,
        root,
        permissions,
        protected_roots,
        running,
        name,
        args,
        None,
        scoped,
        None,
    )
    .await
}
/// A writing worker's `command_run` that needs the host, run by the runtime through
/// this same consent route (`native_commands::reroute`). `note` says why and is kept
/// on the receipt; the consent card names the reason.
#[allow(clippy::too_many_arguments)]
pub(super) async fn execute_rerouted(
    executor: Arc<StoreExecutor>,
    credential: Credential,
    root: PathBuf,
    permissions: Option<Arc<dyn ClientPermissions>>,
    protected_roots: Vec<PathBuf>,
    running: crate::native_commands::Running,
    args: Value,
    note: Value,
) -> CoreResult<Value> {
    execute_as(
        executor,
        credential,
        root,
        permissions,
        protected_roots,
        running,
        "outside_command",
        args,
        Some(note),
        false,
        None,
    )
    .await
}
const WORKER_REPLY_BUDGET: std::time::Duration = std::time::Duration::from_secs(240);

/// How long a worker's host request call waits before it answers pending: the reply
/// budget, or less when the call's launch budget would run out first, so a command
/// still queued for launch admission is parked ([`park_pending`]) before it expires.
fn reply_wait(wire: Option<&cortex_engine::broker::CommandRequest>) -> std::time::Duration {
    let margin = cortex_engine::broker::COMMAND_PARK_MARGIN;
    match wire.map(cortex_engine::broker::CommandRequest::remaining) {
        Some(remaining) if remaining > margin => WORKER_REPLY_BUDGET.min(remaining - margin),
        _ => WORKER_REPLY_BUDGET,
    }
}

/// Owner approval may have consumed the normal parking margin.
async fn worker_reply_due(wire: Option<&cortex_engine::broker::CommandRequest>) {
    let delay = tokio::time::sleep(reply_wait(wire));
    if let Some(request) =
        wire.filter(|request| request.remaining() <= cortex_engine::broker::COMMAND_PARK_MARGIN)
    {
        tokio::select! {
            _ = delay => {}
            _ = request.wait_for_memory_observation() => {}
        }
    } else {
        delay.await;
    }
}

/// The call answers pending: a command not yet launched keeps waiting for launch
/// admission (up to the admission bound) instead of expiring with the call's budget,
/// and its receipt reaches the worker through the deferred-reply continuation.
fn park_pending(wire: Option<&cortex_engine::broker::CommandRequest>) -> bool {
    wire.is_none_or(|wire| wire.park(crate::native_resources::command_admission_bound()))
}

/// Leave ordinary coordinator calls synchronous. A memory wait can begin at
/// either admission gate, including after the normal pending reply point.
async fn coordinator_memory_reply(wire: &cortex_engine::broker::CommandRequest) {
    wire.wait_for_memory_observation().await;
    let delay = wire
        .remaining()
        .saturating_sub(cortex_engine::broker::COMMAND_PARK_MARGIN);
    tokio::time::sleep(delay).await;
}

fn deferred_outside_reply(key: &str) -> Value {
    json!({"state":"pending","complete":false,"settled":false,"request_key":key,
        "message":"Cortex is still observing this host request. End your turn when ready. The runtime will deliver its receipt to this assignment."})
}

/// The pending reply of a host request whose command has not launched yet: it is
/// queued for launch admission and runs once admitted.
fn queued_outside_reply(key: &str) -> Value {
    json!({"state":"pending","launch_state":"queued","complete":false,"settled":false,"request_key":key,
        "message":"This command is queued for launch admission (host memory, CPU or launch contention) and will run when admitted; nothing has run yet and no retry is needed. End your turn when no other work remains; the runtime will deliver its receipt to this assignment."})
}

fn defer_outside_reply_tx(
    db: &rusqlite::Transaction<'_>,
    task: &str,
    channel: &str,
    attempt: &str,
    key: &str,
) -> CoreResult<Value> {
    let raw: String = db
        .query_row(
            "SELECT result_json FROM runtime_requests WHERE task_id=? AND actor=? AND request_key=?
         AND operation='outside_command' AND json_extract(result_json,'$.origin_attempt')=?",
            (task, channel, key, attempt),
            |r| r.get(0),
        )
        .optional()?
        .ok_or(CoreError::Refused("outside_outcome_unknown"))?;
    let receipt: Value = serde_json::from_str(&raw)?;
    if receipt["settled"] == true {
        return Ok(receipt["reply"]
            .get("structuredContent")
            .cloned()
            .unwrap_or(receipt));
    }
    if receipt["reply_deferred"] != true {
        db.execute(
            "UPDATE runtime_requests SET result_json=json_set(result_json,'$.reply_deferred',json('true'))
             WHERE task_id=? AND actor=? AND request_key=?", (task, channel, key),
        )?;
        lifecycle::event_tx(
            db,
            task,
            "NATIVE_OUTSIDE_REPLY_DEFERRED",
            json!({"channel_id":channel,"attempt":attempt,"request_key":key}),
        )?;
    }
    if receipt["handle"].is_object() {
        Ok(deferred_outside_reply(key))
    } else {
        Ok(queued_outside_reply(key))
    }
}

/// The reply for a repeated, still-unsettled outside request of the same attempt:
/// the tracked running reference once the exact launch is observed and waitable,
/// else the pending reply bound to this request. Never a relaunch.
fn in_flight_outside_reply_tx(
    db: &rusqlite::Transaction<'_>,
    task: &str,
    channel: &str,
    attempt: &str,
    key: &str,
    saved: &Value,
) -> CoreResult<Value> {
    let reference = saved["handle"]["reference"]
        .as_str()
        .filter(|r| saved["handle"].is_object() && saved["tool_call_ref"] == *r);
    match reference {
        Some(reference) if saved["wait_supported"] == true => {
            let mut reply = json!({"state":"running","tool_call_ref":reference,
                "complete":false,"settled":false});
            crate::native_commands::suggest_wait(&mut reply, reference)?;
            Ok(reply)
        }
        _ => defer_outside_reply_tx(db, task, channel, attempt, key),
    }
}

async fn defer_outside_reply(
    executor: &StoreExecutor,
    credential: &Credential,
    key: &str,
) -> CoreResult<Value> {
    let (c, key) = (credential.clone(), key.to_owned());
    recv(executor.write(move |db| {
        let i = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
        defer_outside_reply_tx(db, &i.task, &c.channel_id, &i.attempt, &key)
    })?)
    .await
}

pub(super) fn deferred_outside_receipt(
    db: &rusqlite::Connection,
    task: &str,
    channel: &str,
    attempt: &str,
    key: &str,
) -> CoreResult<Option<Value>> {
    let raw: String = db.query_row(
        "SELECT r.result_json FROM runtime_requests r JOIN trusted_channels c
           ON c.task_id=r.task_id AND c.channel_id=r.actor
         LEFT JOIN runtime_nodes n ON n.task_id=c.task_id AND n.assignment_ref=c.assignment_id
         WHERE r.task_id=?1 AND r.actor=?2 AND r.request_key=?3 AND r.operation='outside_command'
           AND c.attempt_id=?4 AND c.revoked_at IS NULL
           AND ((c.role='worker' AND n.status='running' AND n.result_json IS NULL)
             OR (c.role='coordinator' AND c.assignment_id IS NULL
               AND EXISTS(SELECT 1 FROM task_owners o WHERE o.task_id=c.task_id AND o.epoch=c.owner_epoch)))
           AND json_extract(r.result_json,'$.origin_attempt')=?4
           AND json_extract(r.result_json,'$.reply_deferred')=1",
        (task, channel, key, attempt), |r| r.get(0),
    ).optional()?.ok_or(CoreError::Refused("outside_reply_binding_lost"))?;
    let value: Value = serde_json::from_str(&raw)?;
    Ok((value["settled"] == true).then(|| {
        let mut receipt = json!({
            "request_key":key,"tool_call_ref":value["tool_call_ref"],
            "exit_code":value["exit_code"],"signal":value["signal"],
            "failure":value["failure"],"complete":value["complete"],
            "output_complete":value["output_complete"],"large_output_id":value["large_output_id"],
        });
        for field in ["outcome", "launched", "cause", "message", "retry_request_key"] {
            if let Some(detail) = value.get(field) {
                receipt[field] = detail.clone();
            }
        }
        receipt
    }))
}

#[allow(clippy::too_many_arguments)]
async fn execute_as(
    executor: Arc<StoreExecutor>,
    credential: Credential,
    root: PathBuf,
    permissions: Option<Arc<dyn ClientPermissions>>,
    protected_roots: Vec<PathBuf>,
    running: crate::native_commands::Running,
    name: &str,
    args: Value,
    rerouted: Option<Value>,
    scoped: bool,
    ready: Option<ReadyProvider>,
) -> CoreResult<Value> {
    let write = name == "outside_write";
    if !write {
        let argv: Vec<String> = serde_json::from_value(args["argv"].clone())?;
        crate::native_command_credential::request(&argv)?;
    }
    let path = target(&root, &args, write)?;
    let name = name.to_owned();
    let key = args["request_key"]
        .as_str()
        .ok_or(CoreError::Refused("invalid_request"))?
        .to_owned();
    let hash = digest(&serde_json::to_vec(&json!([&name, &args]))?);
    let c = credential.clone();
    let k = key.clone();
    let h = hash.clone();
    let n = name.clone();
    let ready_check = ready.clone();
    let (mode,incoming,saved,who,ru,writing_assignment,worker,coordinator,task)=recv(executor.write(move|db|{
        let (i,writing_assignment)=actor(db,&c,write)?;
        if (i.role == "outcome-provider") != ready_check.is_some() {
            return Err(CoreError::Refused("outcome_action_runtime_required"));
        }
        if i.read_only && write {
            return Err(CoreError::Refused("read_only_outside_command_refused"));
        }
        if write && cortex_core::lifecycle::plan::answer_plan(db, &i.task)? {
            return Err(CoreError::Refused("answer_plan_read_only"));
        }
        // Assignment scope grants project-relative targets only. No mode or
        // outside consent can widen it for a managed Codex channel.
        if scoped && write {
            return Err(CoreError::Refused("write_outside_assignment_scope"));
        }
        let who=i.profile.clone().unwrap_or_else(||i.role.clone());
        let worker = i.role == "worker" && i.assignment.is_some();
        let coordinator = i.role == "coordinator" && i.assignment.is_none();
        let old:Option<(String,String,String)>=db.query_row("SELECT operation,digest,result_json FROM runtime_requests WHERE task_id=? AND actor=? AND request_key=?",
            (&i.task,&c.channel_id,&k),|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
        let mode=access::current(db,&i.task)?;
        if let Some((op,d,result))=old {
            if op!=n || d!=h {return Err(CoreError::Refused("request_key_conflict"));}
            let saved:Value=serde_json::from_str(&result)?;
            if saved["settled"] == true {
                let reply = saved.get("reply").filter(|reply| reply.is_object()).cloned()
                    .unwrap_or_else(|| crate::native_sources::reply(saved));
                return Ok((mode,None,Some(reply),who,false,writing_assignment,worker,coordinator,i.task));
            }
            if n=="outside_command" && saved["reply_deferred"] == true && saved["origin_attempt"] == i.attempt {
                return Ok((mode,None,Some(crate::native_sources::reply(deferred_outside_reply(&k))),who,false,writing_assignment,worker,coordinator,i.task));
            }
            if n=="outside_command" && saved["origin_attempt"] == i.attempt {
                // The same attempt repeats a request whose monitor is still observing it
                // (an engine redelivery or an automatic command_run reroute). The effect
                // was admitted exactly once: never relaunch it and never leave the worker
                // guessing. Answer with the tracked running reference when the launch is
                // observed, otherwise with a pending reply bound to the same request.
                let reply = in_flight_outside_reply_tx(db, &i.task, &c.channel_id, &i.attempt, &k, &saved)?;
                return Ok((mode,None,Some(crate::native_sources::reply(reply)),who,false,writing_assignment,worker,coordinator,i.task));
            }
            if saved["complete"]!=true {return Err(CoreError::Refused("outside_outcome_unknown"));}
            return Ok((mode,None,Some(saved["reply"].clone()),who,false,writing_assignment,worker,coordinator,i.task));
        }
        let mut intent = json!({"complete":false,"mode":mode,"origin_attempt":i.attempt});
        if let Some(ready) = ready_check {
            let source = outcome::authorization(db,&i.task,&ready.spec,&ready.binding)?;
            if source != Some(ready.source) {
                return Err(CoreError::Refused("outcome_owner_authorization_required"));
            }
            intent["ready_action"] = json!({"outcome":ready.spec.id,"binding":ready.binding,"source":ready.source});
            if ready.close {
                outcome::authorize_tx(db,&i.task,&ready.spec.id,&ready.binding,&k,&c.channel_id,ready.source,
                    &ready.snapshot,&ready.work_sets)?;
            }
        }
        let sessions=db.prepare("SELECT session_id FROM acp_host_sessions WHERE task_id=? AND json_extract(client_info,'$.name')='cortex-rust-acp'")?
            .query_map([&i.task],|r|r.get::<_,String>(0))?.collect::<Result<Vec<_>,_>>()?;
        if sessions.len()>1 {return Err(CoreError::Refused("incoming_session_binding_conflict"));}
        db.execute("INSERT INTO runtime_requests VALUES (?,?,?,?,?,?)",
            (&i.task,&k,&c.channel_id,&n,&h,intent.to_string()))?;
        lifecycle::event_tx(db,&i.task,"NATIVE_OUTSIDE_REQUESTED",json!({"channel_id":c.channel_id,"operation":n,"request_key":k,"mode":mode}))?;
        let ru = lifecycle::domain::task_language_tx(db, &i.task)? == "ru";
        Ok((mode,sessions.into_iter().next(),None,who,ru,writing_assignment,worker,coordinator,i.task))
    })?).await?;
    if let Some(saved) = saved {
        return Ok(saved);
    }
    let repeat = if let Some(dispatch) = crate::native_workflow_dispatch::dispatch(&args["argv"]) {
        let task = task.clone();
        recv(
            executor
                .read(move |db| crate::native_workflow_dispatch::previous(db, &task, &dispatch))?,
        )
        .await?
    } else {
        None
    };
    let cause = rerouted.as_ref().and_then(|n| n["reason"].as_str());
    // Record the administrative classification for Auto host commands,
    // including direct outside calls and command_run reroutes.
    let administrative = mode == "auto"
        && name == "outside_command"
        && crate::native_commands::administrative(
            &serde_json::from_value::<Vec<String>>(args["argv"].clone()).unwrap_or_default(),
        );
    let title = match (cause, write, ru) {
        (Some("privilege"), _, false) => "Run on the host: the command uses sudo",
        (Some("privilege"), _, true) => "Запуск на компьютере: команда использует sudo",
        (Some("sandbox_unavailable"), _, false) => {
            "Run on the host: the command sandbox could not start"
        }
        (Some("sandbox_unavailable"), _, true) => {
            "Запуск на компьютере: не удалось запустить песочницу"
        }
        (_, true, false) => "Write outside the project",
        (_, true, true) => "Запись за пределами проекта",
        (_, false, false) => "Run outside the sandbox",
        (_, false, true) => "Запуск вне песочницы",
    };
    let request = json!({"toolCall":{"toolCallId":key,"title":title,
        "kind":if write {"edit"} else {"execute"},"rawInput":args},
        "options":cortex_engine::permission::one_shot_options(ru)});
    let selected_control_plane = protected_roots.iter().any(|root| {
        root.canonicalize()
            .map(|p| path.starts_with(p))
            .unwrap_or(true)
    });
    // Auto decides eligible outside effects. A declared home-store write is
    // refused in every mode, including when its sidecar does not exist yet.
    use cortex_engine::permission::PathClass;
    let class = match crate::native_engine_policy::path_class(&root, &path) {
        PathClass::Ordinary
            if selected_control_plane
                || protected(&path)
                || crate::native_command_sandbox::policy::protected_target(&root, &path) =>
        {
            PathClass::Control
        }
        class => class,
    };
    let rule = match class {
        _ if administrative => "administrative_command",
        PathClass::LiveStore => "cortex_live_store",
        PathClass::Private => "cortex_private",
        PathClass::Credential => "credential",
        PathClass::Control => "control_target",
        PathClass::Ordinary if write => "outside_write",
        PathClass::Ordinary => "outside_command",
    };
    use crate::native_owner_decisions::Owner;
    let sealed_write = class == PathClass::LiveStore
        && write
        && (mode != "auto"
            || crate::native_store_policy::in_home_store(&std::env::vars_os().collect(), &path));
    let (approved, decider) = if sealed_write {
        (false, "runtime".to_owned())
    } else if let Some(ready) = &ready {
        (true, format!("owner_steering:{}", ready.source))
    } else if mode == "auto" && repeat.is_none() {
        // Auto approves eligible outside effects: deletions and administrative
        // commands included.
        (true, format!("mode:{mode}"))
    } else {
        let mut card = cortex_engine::permission::owner_card(&request, &who, rule, ru);
        // Preserve the actual reason this command was rerouted, even when cwd is present.
        if matches!(cause, Some("privilege" | "sandbox_unavailable")) {
            let prompt = card["toolCall"]["title"].as_str().unwrap_or_default();
            let separator = if ru { " " } else { ". " };
            card["toolCall"]["title"] = json!(format!("{prompt}{separator}{title}."));
        }
        let mut details =
            crate::native_owner_decisions::details(&request, &who, rule, &mode, false);
        if let Some(prior) = &repeat {
            let prompt = prior.message(ru);
            card["toolCall"]["title"] = json!(prompt);
            details["why"] = json!(prompt);
        }
        match crate::native_owner_decisions::ask_bounded(
            &executor,
            &credential,
            permissions,
            incoming,
            &key,
            &card,
            details,
            cortex_engine::broker::command_cancellation(),
        )
        .await
        {
            Ok(Owner::Allowed) => (true, "owner".to_owned()),
            Ok(Owner::Denied) => (false, "owner".to_owned()),
            Ok(Owner::Withdrawn(reason)) => (false, format!("withdrawn:{reason}")),
            Ok(Owner::Unavailable) => (false, "no_owner_client".to_owned()),
            Err(e) => (false, format!("error:{}", e.code())),
        }
    };
    let result = async {
        if sealed_write {
            return Err(CoreError::Refused("cortex_live_store"));
        }
        if !approved {
            return Err(CoreError::Refused("outside_action_not_confirmed"));
        }
        let c = credential.clone();
        let expected = mode.clone();
        recv(executor.write(move |db| still_confirmed(db, &c, &expected))?)
        .await?;
        observe_before_outside_effect(&executor, &credential, &root, true).await?;
        if write {
            let root = root.clone();
            let data = args["content"]
                .as_str()
                .ok_or(CoreError::Refused("invalid_content"))?
                .as_bytes()
                .to_vec();
            let args = args.clone();
            let c = credential.clone();
            let expected = mode.clone();
            recv(executor.write(move |db| {
                writer(db, &c)?;
                still_confirmed(db, &c, &expected)?;
                atomic_write(&root, &args, &data)
            })?).await
        } else if worker && args["allow_wait"] == true {
            let (started, mut launch) = tokio::sync::watch::channel(None);
            let wire = cortex_engine::broker::command_cancellation();
            let waiting = crate::native_commands::OutsideWait {
                dispatch_approval: repeat.clone(), started: Some(started),
                wire_cancel: wire.clone(),
                rule: rule.to_owned(), decider: decider.clone(),
            };
            let pending_reroute = rerouted.clone();
            let mut job = tokio::spawn(monitor_outside_command(
                executor.clone(), credential.clone(), running, path, args.clone(), mode.clone(),
                rerouted, writing_assignment, waiting, task.clone(),
            ));
            // Preparation and permission time never count as elapsed payload time.
            // The published reference means the exact child already launched.
            let observed = async {
                launch.wait_for(Option::is_some).await.ok().and_then(|value| value.clone())
            };
            let reference = tokio::select! {
                joined = &mut job => return joined.map_err(|_| CoreError::Refused("outside_outcome_unknown"))?,
                state = observed => state,
                _ = worker_reply_due(wire.as_ref()) => {
                    if park_pending(wire.as_ref()) {
                        return defer_outside_reply(&executor, &credential, &key).await;
                    }
                    return job.await.map_err(|_| CoreError::Refused("outside_outcome_unknown"))?;
                }
            };
            if let Some(reference) = reference {
                if let Ok(joined) = tokio::time::timeout(std::time::Duration::from_secs(5), &mut job).await {
                    return joined.map_err(|_| CoreError::Refused("outside_outcome_unknown"))?;
                }
                let mut reply = json!({"state":"running","tool_call_ref":reference,"complete":false,
                    "settled":false});
                crate::native_commands::suggest_wait(&mut reply, &reference)?;
                if let Some(note) = pending_reroute {
                    reply["rerouted"] = note;
                }
                Ok(reply)
            } else {
                job.await.map_err(|_| CoreError::Refused("outside_outcome_unknown"))?
            }
        } else {
            let wire = cortex_engine::broker::command_cancellation();
            let waiting = crate::native_commands::OutsideWait {
                dispatch_approval: repeat.clone(), started: None,
                wire_cancel: wire.clone(),
                rule: rule.to_owned(), decider: decider.clone(),
            };
            let mut job = tokio::spawn(monitor_outside_command(
                executor.clone(), credential.clone(), running, path, args.clone(), mode.clone(),
                rerouted, writing_assignment, waiting, task.clone(),
            ));
            if worker {
                tokio::select! {
                    biased;
                    joined = &mut job => joined.map_err(|_| CoreError::Refused("outside_outcome_unknown"))?,
                    _ = worker_reply_due(wire.as_ref()) => {
                        if park_pending(wire.as_ref()) {
                            defer_outside_reply(&executor, &credential, &key).await
                        } else {
                            job.await.map_err(|_| CoreError::Refused("outside_outcome_unknown"))?
                        }
                    }
                }
            } else {
                if let Some(request) = wire.as_ref().filter(|_| coordinator) {
                    tokio::select! {
                        biased;
                        joined = &mut job => return joined.map_err(|_| CoreError::Refused("outside_outcome_unknown"))?,
                        _ = coordinator_memory_reply(request) => {
                            if request.park(crate::native_resources::command_admission_bound()) {
                                return defer_outside_reply(&executor, &credential, &key).await;
                            }
                        }
                    }
                }
                job.await.map_err(|_| CoreError::Refused("outside_outcome_unknown"))?
            }
        }
    }
    .await;
    // Retain refusals too: denial or an uncertain effect must never silently rerun.
    let reply = match result {
        Ok(value) => {
            json!({"content":[{"type":"text","text":value.to_string()}],"structuredContent":value,"isError":false})
        }
        Err(e) => json!({"content":[{"type":"text","text":e.code()}],"isError":true}),
    };
    // The monitor owns the command receipt. In particular, returning a pending
    // waitable reply must not replace the flat intent needed for settlement.
    let response = &reply["structuredContent"];
    if !write
        && (response["settled"] == true
            || response["wait_supported"] == true
            || response["state"] == "pending")
    {
        return Ok(reply);
    }
    let c = credential;
    let v = reply.clone();
    recv(executor.write(move|db|{
        let i=channels::authenticate(db,&c.channel_id,c.secret(),true)?;
        let changed = db.execute("UPDATE runtime_requests SET result_json=?
            WHERE task_id=? AND actor=? AND request_key=? AND operation=? AND digest=?
            AND json_type(result_json,'$.handle') IS NOT 'object'
            AND json_extract(result_json,'$.launch_protocol') IS NOT ?
            AND json_extract(result_json,'$.settled') IS NOT 1",
            (json!({"complete":true,"reply":v}).to_string(),&i.task,&c.channel_id,&key,&name,&hash,
                crate::native_commands::OUTSIDE_LAUNCH_PROTOCOL))?;
        if changed != 0 {
            lifecycle::event_tx(db,&i.task,"NATIVE_OUTSIDE_SETTLED",json!({"channel_id":c.channel_id,"operation":name,"request_key":key,"mode":mode,"allowed":approved,"rule":rule,"decider":decider}))?;
        }
        Ok(())
    })?).await?;
    Ok(reply)
}
fn atomic_write(root: &Path, args: &Value, data: &[u8]) -> CoreResult<Value> {
    use std::{
        ffi::CString,
        fs::File,
        io::Write,
        os::fd::{AsRawFd, FromRawFd},
    };
    let p = target(root, args, true)?;
    let mut folder = File::open("/")?;
    let parent = p
        .parent()
        .ok_or(CoreError::Refused("outside_parent_unavailable"))?;
    for c in parent.components().skip(1) {
        let part = CString::new(c.as_os_str().as_encoded_bytes())
            .map_err(|_| CoreError::Refused("invalid_path"))?;
        let fd = unsafe {
            libc::openat(
                folder.as_raw_fd(),
                part.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(CoreError::Refused("outside_parent_unavailable"));
        }
        folder = unsafe { File::from_raw_fd(fd) };
    }
    let name = CString::new(p.file_name().unwrap().as_encoded_bytes())
        .map_err(|_| CoreError::Refused("invalid_path"))?;
    let temp = CString::new(format!(
        ".cortex-write-{}",
        crate::native_effects::identity()?
    ))
    .unwrap();
    let fd = unsafe {
        libc::openat(
            folder.as_raw_fd(),
            temp.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        return Err(CoreError::Refused("outside_write_unavailable"));
    }
    let mut file = unsafe { File::from_raw_fd(fd) };
    let effect = (|| -> CoreResult<()> {
        file.write_all(data)?;
        file.sync_all()?;
        if unsafe {
            libc::renameat(
                folder.as_raw_fd(),
                temp.as_ptr(),
                folder.as_raw_fd(),
                name.as_ptr(),
            )
        } < 0
        {
            return Err(CoreError::Refused("outside_write_unavailable"));
        }
        folder.sync_all()?;
        Ok(())
    })();
    if effect.is_err() {
        unsafe { libc::unlinkat(folder.as_raw_fd(), temp.as_ptr(), 0) };
    }
    effect?;
    Ok(json!({"path":p,"byte_count":data.len(),"sha256":digest(data)}))
}

/// A gateway file call (`project_read`, `project_write`, `project_edit`) on a
/// protected project path, decided by the runtime before the call runs: a read of
/// Git control files is an ordinary read; a write of a live store file is refused
/// in every mode (`cortex_live_store`); any other access to Cortex private state
/// and a write of Git control files or of a credential file are allowed on request: Auto allows, Guarded
/// and Development ask the owner (Allow once / Deny). Each decision is one
/// `NATIVE_PROTECTED_PATH_DECIDED` event. `Ok(())` admits exactly this call.
pub(super) async fn admit_protected(
    executor: Arc<StoreExecutor>,
    credential: Credential,
    root: PathBuf,
    permissions: Option<Arc<dyn ClientPermissions>>,
    name: &str,
    args: &Value,
    protection: crate::native_project::Protected,
) -> CoreResult<()> {
    use crate::native_project::Protected;
    let read = name == "project_read";
    let path = args["path"]
        .as_str()
        .ok_or(CoreError::Refused("invalid_arguments"))?
        .to_owned();
    let rule = match (protection, read) {
        // Reading Git control files or a credential file is an ordinary gateway read.
        (Protected::Git | Protected::Credential, true) => return Ok(()),
        (Protected::Credential, false) => "credential",
        (Protected::LiveStore, false) => "cortex_live_store",
        (Protected::Git, false) => "control_target",
        (Protected::Private | Protected::LiveStore, _) => "cortex_private",
    };
    let key = match args["request_key"].as_str() {
        Some(key) => format!("protected:{key}"),
        None => format!(
            "protected:{}",
            digest(&serde_json::to_vec(&json!([name, args]))?)
        ),
    };
    let c = credential.clone();
    let (mode, incoming, who, ru) = recv(executor.write(move |db| {
        let i = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
        let sessions = db.prepare("SELECT session_id FROM acp_host_sessions WHERE task_id=? AND json_extract(client_info,'$.name')='cortex-rust-acp'")?
            .query_map([&i.task], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
        if sessions.len() > 1 {
            return Err(CoreError::Refused("incoming_session_binding_conflict"));
        }
        let ru = lifecycle::domain::task_language_tx(db, &i.task)? == "ru";
        Ok((access::current(db, &i.task)?, sessions.into_iter().next(),
            i.profile.clone().unwrap_or_else(|| i.role.clone()), ru))
    })?).await?;
    let absolute = root.join(&path);
    let request = json!({"toolCall":{"toolCallId":key,"title":name,
        "kind":if read {"read"} else {"edit"},"locations":[{"path":absolute}],
        "rawInput":{"path":absolute}},
        "options":cortex_engine::permission::one_shot_options(ru)});
    use crate::native_owner_decisions::Owner;
    let (allowed, decider) = if rule == "cortex_live_store" {
        (false, "runtime".to_owned())
    } else if mode == "auto" {
        (true, format!("mode:{mode}"))
    } else {
        let card = cortex_engine::permission::owner_card(&request, &who, rule, ru);
        let details = crate::native_owner_decisions::details(&request, &who, rule, &mode, false);
        match crate::native_owner_decisions::ask_bounded(
            &executor,
            &credential,
            permissions,
            incoming,
            &key,
            &card,
            details,
            cortex_engine::broker::command_cancellation(),
        )
        .await
        {
            Ok(Owner::Allowed) => (true, "owner".to_owned()),
            Ok(Owner::Denied) => (false, "owner".to_owned()),
            Ok(Owner::Withdrawn(reason)) => (false, format!("withdrawn:{reason}")),
            Ok(Owner::Unavailable) => (false, "no_owner_client".to_owned()),
            Err(e) => (false, format!("error:{}", e.code())),
        }
    };
    let c = credential;
    let operation = name.to_owned();
    let expected = mode.clone();
    recv(executor.write(move |db| {
        let i = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
        // An allowance holds only under the access mode it was decided in.
        if allowed && access::current(db, &i.task)? != expected {
            return Err(CoreError::Refused("access_mode_changed"));
        }
        lifecycle::event_tx(
            db,
            &i.task,
            "NATIVE_PROTECTED_PATH_DECIDED",
            json!({
            "channel_id": c.channel_id, "operation": operation, "path": path,
            "mode": expected, "allowed": allowed, "rule": rule, "decider": decider}),
        )?;
        Ok(())
    })?)
    .await?;
    if allowed {
        Ok(())
    } else if rule == "cortex_live_store" {
        Err(CoreError::Refused("cortex_live_store"))
    } else {
        Err(CoreError::Refused("protected_path_not_confirmed"))
    }
}

/// A gateway `project_read` of an absolute host path (the only way the gateway
/// reads outside the project), decided by the runtime with the same table every
/// native read gets (`cortex_engine::permission::classify`): inside the project
/// allowed, outside the project and credential or private state asked in Guarded
/// (Development allows outside ordinary reads), Auto allows, and every decision is
/// one `NATIVE_PROTECTED_PATH_DECIDED` event. A batched read never waits for an
/// owner: it is refused unless the table allows it. `Ok(())` admits exactly this call.
pub(super) async fn admit_host_read(
    executor: Arc<StoreExecutor>,
    credential: Credential,
    root: PathBuf,
    permissions: Option<Arc<dyn ClientPermissions>>,
    name: &str,
    args: &Value,
    batched: bool,
) -> CoreResult<()> {
    use cortex_engine::permission::{self, Action};
    let path = args["path"]
        .as_str()
        .ok_or(CoreError::Refused("invalid_arguments"))?
        .to_owned();
    let key = match args["request_key"].as_str() {
        Some(key) => format!("hostread:{key}"),
        None => format!(
            "hostread:{}",
            digest(&serde_json::to_vec(&json!([name, args]))?)
        ),
    };
    let c = credential.clone();
    let (mode, incoming, who, ru, read_only, consultant) = recv(executor.write(move |db| {
        let i = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
        let sessions = db.prepare("SELECT session_id FROM acp_host_sessions WHERE task_id=? AND json_extract(client_info,'$.name')='cortex-rust-acp'")?
            .query_map([&i.task], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
        if sessions.len() > 1 {
            return Err(CoreError::Refused("incoming_session_binding_conflict"));
        }
        let ru = lifecycle::domain::task_language_tx(db, &i.task)? == "ru";
        Ok((access::current(db, &i.task)?, sessions.into_iter().next(),
            i.profile.clone().unwrap_or_else(|| i.role.clone()), ru,
            crate::native_engine_policy::read_only(&i),
            matches!(i.profile.as_deref(), Some("worker-senior-consultant" | "senior-consultant"))))
    })?).await?;
    let request = json!({"toolCall":{"toolCallId":key,"title":name,
        "kind":"read","locations":[{"path":path}],"rawInput":{"path":path}},
        "options":permission::one_shot_options(ru)});
    let class = |p: &Path| crate::native_engine_policy::path_class(&root, p);
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|h| h.is_absolute());
    let verdict = permission::classify(
        &request,
        &permission::Facts {
            access: &mode,
            read_only,
            consultant,
            root: &root,
            home: home.as_deref(),
            mcp_servers: &[],
            class: &class,
        },
    );
    use crate::native_owner_decisions::Owner;
    let (allowed, decider) = match verdict.action {
        Action::Allow => (true, format!("mode:{mode}")),
        Action::Refuse => (false, "runtime".to_owned()),
        Action::Ask { .. } if batched => (false, "batched".to_owned()),
        Action::Ask { .. } => {
            let card = permission::owner_card(&request, &who, verdict.rule, ru);
            let details =
                crate::native_owner_decisions::details(&request, &who, verdict.rule, &mode, false);
            match crate::native_owner_decisions::ask_bounded(
                &executor,
                &credential,
                permissions,
                incoming,
                &key,
                &card,
                details,
                cortex_engine::broker::command_cancellation(),
            )
            .await
            {
                Ok(Owner::Allowed) => (true, "owner".to_owned()),
                Ok(Owner::Denied) => (false, "owner".to_owned()),
                Ok(Owner::Withdrawn(reason)) => (false, format!("withdrawn:{reason}")),
                Ok(Owner::Unavailable) => (false, "no_owner_client".to_owned()),
                Err(e) => (false, format!("error:{}", e.code())),
            }
        }
    };
    let rule = verdict.rule;
    // An ordinary read inside the project is the everyday case and is not recorded.
    let plain = allowed && matches!(rule, "native_read" | "auto");
    let c = credential;
    let operation = name.to_owned();
    let expected = mode.clone();
    recv(executor.write(move |db| {
        let i = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
        if allowed && access::current(db, &i.task)? != expected {
            return Err(CoreError::Refused("access_mode_changed"));
        }
        if plain {
            return Ok(());
        }
        lifecycle::event_tx(
            db,
            &i.task,
            "NATIVE_PROTECTED_PATH_DECIDED",
            json!({
            "channel_id": c.channel_id, "operation": operation, "path": path,
            "mode": expected, "allowed": allowed, "rule": rule, "decider": decider}),
        )?;
        Ok(())
    })?)
    .await?;
    if allowed {
        Ok(())
    } else {
        Err(CoreError::Refused("protected_path_not_confirmed"))
    }
}

#[cfg(test)]
mod deferred_reply_tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn coordinator_memory_reply_requires_a_real_wait_and_respects_cancellation() {
        let (close, receiver) = tokio::sync::watch::channel(false);
        let wire = cortex_engine::broker::CommandRequest::new(receiver, Duration::from_secs(10));
        assert!(
            tokio::time::timeout(Duration::from_millis(25), coordinator_memory_reply(&wire))
                .await
                .is_err()
        );
        wire.set_waiting_for_memory(true);
        tokio::time::timeout(Duration::from_secs(1), coordinator_memory_reply(&wire))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), worker_reply_due(Some(&wire)))
            .await
            .unwrap();
        close.send_replace(true);
        assert!(!wire.park(Duration::from_secs(10)));
        assert_eq!(wire.refusal(), Some("command_cancelled_before_start"));
    }

    #[test]
    fn coordinator_memory_receipt_is_bound_to_the_live_attempt_and_delivered_once() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(include_str!("../../cortex-core/src/store/schema.sql"))
            .unwrap();
        let db = db.transaction().unwrap();
        db.execute_batch("INSERT INTO tasks VALUES ('t','/project','now');
            INSERT INTO runtime_tasks(task_id,state,revision,goal,created_at,updated_at)
              VALUES ('t','PLANNING',1,'work','now','now');
            INSERT INTO task_owners VALUES ('t','owner',1,'now');
            INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,attempt_id,assignment_id,owner_epoch,issued_at)
              VALUES ('channel','fixture','t','thread','coordinator','attempt',NULL,1,'now');").unwrap();
        db.execute("INSERT INTO runtime_requests VALUES ('t','request','channel','outside_command','digest',?)",
            [json!({"origin_attempt":"attempt","complete":false}).to_string()]).unwrap();
        let read = || deferred_outside_receipt(&db, "t", "channel", "attempt", "request");
        assert!(read().is_err());
        for _ in 0..2 {
            let pending =
                defer_outside_reply_tx(&db, "t", "channel", "attempt", "request").unwrap();
            assert_eq!(pending["launch_state"], "queued");
            assert!(read().unwrap().is_none());
        }
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM runtime_events WHERE type='NATIVE_OUTSIDE_REPLY_DEFERRED'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
        db.execute(
            "UPDATE runtime_requests SET result_json=json_set(result_json,
            '$.tool_call_ref','native-command:fixture','$.exit_code',7,'$.settled',json('true'))",
            [],
        )
        .unwrap();
        assert_eq!(read().unwrap().unwrap()["exit_code"], 7);
        db.execute(
            "UPDATE runtime_requests SET result_json=json_set(result_json,
            '$.exit_code',NULL,'$.failure','command_not_started','$.outcome','not_started',
            '$.launched',json('false'),'$.cause','command_admission_timeout',
            '$.message','Nothing ran.','$.retry_request_key','fresh')",
            [],
        )
        .unwrap();
        let refused = read().unwrap().unwrap();
        assert_eq!(refused["failure"], "command_not_started");
        assert_eq!(refused["outcome"], "not_started");
        assert_eq!(refused["launched"], false);
        assert_eq!(refused["cause"], "command_admission_timeout");
        assert_eq!(refused["message"], "Nothing ran.");
        assert_eq!(refused["retry_request_key"], "fresh");
        assert!(deferred_outside_receipt(&db, "t", "channel", "other", "request").is_err());
        assert!(deferred_outside_receipt(&db, "t", "other", "attempt", "request").is_err());
        assert!(deferred_outside_receipt(&db, "t", "channel", "attempt", "other").is_err());
        db.execute("UPDATE task_owners SET epoch=2", []).unwrap();
        assert!(read().is_err());
        db.execute("UPDATE task_owners SET epoch=1", []).unwrap();
        db.execute("UPDATE trusted_channels SET revoked_at='stopped'", [])
            .unwrap();
        assert!(read().is_err());
    }

    #[test]
    fn repeated_in_flight_request_gets_a_tracked_reply_not_outcome_unknown() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(include_str!("../../cortex-core/src/store/schema.sql"))
            .unwrap();
        let db = db.transaction().unwrap();
        db.execute_batch("INSERT INTO tasks VALUES ('t','/project','now');
            INSERT INTO runtime_tasks(task_id,state,revision,goal,created_at,updated_at)
              VALUES ('t','EXECUTING',1,'work','now','now');
            INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]','[]','execution','running','a',NULL);
            INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,attempt_id,assignment_id,owner_epoch,issued_at)
              VALUES ('channel','fixture','t','thread','worker','attempt','a',1,'now');").unwrap();
        let saved = json!({"origin_attempt":"attempt","complete":false,"wait_supported":true,
            "tool_call_ref":"native-command:0123456789ab-cdef01234567","handle":{"reference":"native-command:0123456789ab-cdef01234567"}});
        db.execute("INSERT INTO runtime_requests VALUES ('t','request','channel','outside_command','digest',?)",
            [saved.to_string()]).unwrap();
        // Launch observed and waitable: the tracked running reference.
        let reply =
            in_flight_outside_reply_tx(&db, "t", "channel", "attempt", "request", &saved).unwrap();
        assert_eq!(reply["state"], "running");
        assert_eq!(
            reply["tool_call_ref"],
            "native-command:0123456789ab-cdef01234567"
        );
        assert_eq!(reply["wait_supported"], true);
        assert_eq!(reply["next_action"], "command_wait");
        let guidance = reply["message"].as_str().unwrap();
        assert!(guidance.contains("tool_call_ref native-command:0123456789ab-cdef01234567"));
        assert!(
            guidance.contains("fresh request_key")
                && guidance.contains("retrying the identical wait")
        );
        // Not waitable or not yet launched: a pending reply bound to the request.
        for unsettled in [
            json!({"origin_attempt":"attempt","complete":false}),
            json!({"origin_attempt":"attempt","complete":false,"tool_call_ref":"native-command:0123456789ab-cdef01234567",
                "handle":{"reference":"native-command:0123456789ab-cdef01234567"}}),
        ] {
            let reply =
                in_flight_outside_reply_tx(&db, "t", "channel", "attempt", "request", &unsettled)
                    .unwrap();
            assert_eq!(reply["state"], "pending");
            assert_eq!(reply["request_key"], "request");
        }
    }

    /// Owner stores 2026-12-11: a host command still queued for admission expired with
    /// its call's 240-second launch budget while the call itself waited 240 seconds. The
    /// call now answers before the budget runs out and parks the request, so the command
    /// keeps waiting for admission and its receipt is delivered later.
    #[tokio::test]
    async fn a_pending_host_request_answers_and_parks_before_its_launch_budget_expires() {
        let margin = cortex_engine::broker::COMMAND_PARK_MARGIN;
        let wire = |budget| {
            cortex_engine::broker::CommandRequest::new(tokio::sync::watch::channel(false).1, budget)
        };
        assert_eq!(reply_wait(None), WORKER_REPLY_BUDGET);
        let at_ingress = reply_wait(Some(&wire(Duration::from_secs(240))));
        assert!(
            at_ingress <= Duration::from_secs(240) - margin,
            "{at_ingress:?}"
        );
        assert!(at_ingress > Duration::from_secs(170), "{at_ingress:?}");
        assert_eq!(
            reply_wait(Some(&wire(Duration::from_secs(3600)))),
            WORKER_REPLY_BUDGET
        );
        assert_eq!(
            reply_wait(Some(&wire(Duration::from_secs(10)))),
            WORKER_REPLY_BUDGET
        );
        let request = wire(Duration::from_secs(240));
        let monitor = request.clone();
        assert!(park_pending(Some(&request)));
        assert!(monitor.parked());
        assert!(monitor.remaining() > Duration::from_secs(240));
        assert!(park_pending(None));
    }

    #[tokio::test(start_paused = true)]
    async fn worker_reads_the_same_receipt_after_a_long_admission_wait() {
        let start = tokio::time::Instant::now();
        let mut job = tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(313)).await;
            0
        });
        assert!(tokio::time::timeout(WORKER_REPLY_BUDGET, &mut job)
            .await
            .is_err());
        assert_eq!(start.elapsed(), Duration::from_secs(240));

        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(include_str!("../../cortex-core/src/store/schema.sql"))
            .unwrap();
        let db = db.transaction().unwrap();
        db.execute_batch("INSERT INTO tasks VALUES ('t','/project','now');
            INSERT INTO runtime_tasks(task_id,state,revision,goal,created_at,updated_at)
              VALUES ('t','EXECUTING',1,'work','now','now');
            INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]','[]','execution','running','a',NULL);
            INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,attempt_id,assignment_id,owner_epoch,issued_at)
              VALUES ('channel','fixture','t','thread','worker','attempt','a',1,'now');").unwrap();
        db.execute("INSERT INTO runtime_requests VALUES ('t','request','channel','outside_command','digest',?)",
            [json!({"origin_attempt":"attempt","complete":false}).to_string()]).unwrap();
        let first = defer_outside_reply_tx(&db, "t", "channel", "attempt", "request").unwrap();
        assert_eq!(first["state"], "pending");
        assert_eq!(first["request_key"], "request");
        // Not launched yet: the pending reply says it is queued and will run.
        assert_eq!(first["launch_state"], "queued");
        assert!(first["message"]
            .as_str()
            .unwrap()
            .contains("will run when admitted"));
        assert_eq!(
            defer_outside_reply_tx(&db, "t", "channel", "attempt", "request").unwrap(),
            first
        );
        assert!(defer_outside_reply_tx(&db, "t", "channel", "other-attempt", "request").is_err());
        assert!(
            deferred_outside_receipt(&db, "t", "channel", "attempt", "request")
                .unwrap()
                .is_none()
        );

        assert_eq!(job.await.unwrap(), 0);
        assert_eq!(start.elapsed(), Duration::from_secs(313));
        lifecycle::event_tx(
            &db,
            "t",
            "NATIVE_COMMAND_STARTED",
            json!({"ref":"native-command:fixture","channel_id":"channel"}),
        )
        .unwrap();
        db.execute("UPDATE runtime_requests SET result_json=json_set(result_json,
            '$.tool_call_ref','native-command:fixture','$.exit_code',0,'$.settled',json('true'),
            '$.complete',json('true')) WHERE task_id='t' AND actor='channel' AND request_key='request'", []).unwrap();
        let receipt = deferred_outside_receipt(&db, "t", "channel", "attempt", "request")
            .unwrap()
            .unwrap();
        assert_eq!(receipt["exit_code"], 0);
        assert_eq!(receipt["request_key"], "request");
        assert_eq!(receipt["tool_call_ref"], "native-command:fixture");
        assert!(deferred_outside_receipt(&db, "t", "channel", "other-attempt", "request").is_err());
        assert!(deferred_outside_receipt(&db, "t", "other-channel", "attempt", "request").is_err());
        assert!(deferred_outside_receipt(&db, "t", "channel", "attempt", "other-key").is_err());
        for event in ["NATIVE_COMMAND_STARTED", "NATIVE_OUTSIDE_REPLY_DEFERRED"] {
            assert_eq!(
                db.query_row(
                    "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type=?",
                    [event],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
                1
            );
        }
    }
}

use cortex_core::lifecycle::{completion::EvidenceSnapshot, outcome_readiness as outcome};

#[derive(Clone)]
struct ReadyProvider {
    spec: outcome::Spec,
    binding: String,
    source: i64,
    close: bool,
    snapshot: Arc<EvidenceSnapshot>,
    work_sets: Arc<BTreeMap<Vec<String>, String>>,
}

pub(super) async fn github_origin(root: &Path) -> CoreResult<String> {
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        tokio::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["remote", "get-url", "--all", "origin"])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| CoreError::Refused("outcome_github_origin_unverified"))??;
    let body = std::str::from_utf8(&output.stdout)
        .map_err(|_| CoreError::Refused("outcome_github_origin_unverified"))?;
    if !output.status.success() || body.lines().count() != 1 {
        return Err(CoreError::Refused("outcome_github_origin_unverified"));
    }
    outcome::github_repository(body).ok_or(CoreError::Refused("outcome_github_origin_unverified"))
}

pub(super) async fn readiness_inputs(
    executor: &StoreExecutor,
    root: &Path,
    task: &str,
    spec: &outcome::Spec,
) -> CoreResult<(Arc<EvidenceSnapshot>, Arc<BTreeMap<Vec<String>, String>>)> {
    let id = task.to_owned();
    let spec = spec.clone();
    let cwd = root.to_path_buf();
    let (paths, checks, checkout) = recv(executor.read(move |db| {
        let Some((execution_event, event)) = outcome::execution(db, &id, &spec)? else {
            return Ok((Vec::new(), Vec::new(), None));
        };
        let mut receipt = json!({"cwd":cwd});
        cortex_core::workspace::worktrees::bind_outside_receipt(db, &id, &mut receipt)?;
        let checkout = receipt.get("checkout").is_some().then_some(receipt);
        let checks = outcome::verification_sources(db, &id, &spec, &event)?
            .into_iter()
            .flat_map(|source| outcome::check_inputs(&source["result"]))
            .collect::<Vec<_>>();
        Ok((
            lifecycle::outcome_review::paths(db, &id, &spec, execution_event)?.unwrap_or_default(),
            checks,
            checkout,
        ))
    })?)
    .await?;
    let mut snapshot = match crate::native_effects::observe(root.to_owned()).await {
        Ok(snapshot) => snapshot,
        Err(CoreError::Refused("project_unobservable_changed_while_reading")) => EvidenceSnapshot {
            incomplete: true,
            ..Default::default()
        },
        Err(error) => return Err(error),
    };
    let root = root.to_owned();
    let (task_files, work_sets) = tokio::task::spawn_blocking(move || {
        let files = crate::native_change_set::identify(&root, paths.into_iter().collect());
        let work_sets = checks
            .into_iter()
            .filter_map(|scope| crate::native_work_set::digest(&root, &scope).map(|d| (scope, d)))
            .collect();
        (files, work_sets)
    })
    .await
    .map_err(|_| CoreError::Refused("outcome_observation_failed"))?;
    snapshot.task_files = task_files;
    snapshot.checkout_evidence = checkout;
    Ok((Arc::new(snapshot), Arc::new(work_sets)))
}

/// Fixed provider arguments use the ordinary durable host-command supervisor.
/// A fresh read before every launch also reconciles an earlier uncertain effect.
#[allow(clippy::too_many_arguments)]
pub(super) async fn execute_outcome(
    executor: Arc<StoreExecutor>,
    credential: Credential,
    root: PathBuf,
    permissions: Option<Arc<dyn ClientPermissions>>,
    protected_roots: Vec<PathBuf>,
    running: crate::native_commands::Running,
    args: Value,
) -> CoreResult<Value> {
    let outcome_id = args["outcome"]
        .as_str()
        .ok_or(CoreError::Refused("invalid_request"))?
        .to_owned();
    let request = args["request_key"]
        .as_str()
        .ok_or(CoreError::Refused("invalid_request"))?;
    let c = credential.clone();
    let lookup = outcome_id.clone();
    let (task, spec) = recv(executor.read(move |db| {
        let id = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
        if id.role != "outcome-provider" {
            return Err(CoreError::Refused("outcome_action_runtime_required"));
        }
        let spec = outcome::specs(db, &id.task)?
            .into_iter()
            .find(|spec| spec.id == lookup)
            .ok_or(CoreError::Refused("outcome_ready_action_unknown"))?;
        Ok((id.task, spec))
    })?)
    .await?;
    let (snapshot, work_sets) = readiness_inputs(&executor, &root, &task, &spec).await?;
    let (t, id, obs, sets) = (
        task.clone(),
        outcome_id.clone(),
        snapshot.clone(),
        work_sets.clone(),
    );
    let current = recv(executor.read(move |db| outcome::status(db, &t, &id, &obs, &sets))?).await?;
    if args["apply"] != true
        || !matches!(
            current["state"].as_str(),
            Some("ready" | "reconciliation_required")
        )
    {
        return Ok(crate::native_sources::reply(current));
    }
    if github_origin(&root).await? != spec.repository {
        return Err(CoreError::Refused("outcome_github_origin_unverified"));
    }
    let binding = current["binding"]
        .as_str()
        .ok_or(CoreError::Refused("outcome_not_ready"))?
        .to_owned();
    let source = ready_owner(
        &executor,
        &credential,
        &task,
        &spec,
        &binding,
        request,
        permissions,
    )
    .await?;
    let prefix = digest(&serde_json::to_vec(&json!([request, &task, &outcome_id]))?);
    let read = |step: &str| format!("outcome-read-{}-{step}", &prefix[..40]);
    let close_key = format!("outcome-close-{}", &prefix[..40]);
    let run = |key: String, argv: Vec<String>, ready: ReadyProvider| {
        execute_as(
            executor.clone(),
            credential.clone(),
            root.clone(),
            None,
            protected_roots.clone(),
            running.clone(),
            "outside_command",
            json!({"argv":argv,"request_key":key,"timeout_seconds":30}),
            None,
            false,
            Some(ready),
        )
    };
    let ready = ReadyProvider {
        spec: spec.clone(),
        binding: binding.clone(),
        source,
        close: false,
        snapshot,
        work_sets,
    };
    let reconcile = |key: String| {
        let (t, id, b, c) = (
            task.clone(),
            outcome_id.clone(),
            binding.clone(),
            credential.clone(),
        );
        async {
            recv(executor.write(move |db| {
                let identity = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
                if identity.task != t {
                    return Err(CoreError::Refused("channel_identity_changed"));
                }
                outcome::observe_provider_tx(db, &t, &id, &b, &c.channel_id, &key)
            })?)
            .await
        }
    };
    let before = read("before");
    run(before.clone(), spec.view_argv(), ready.clone()).await?;
    let observed = reconcile(before).await?;
    if observed["provider_state"] == "CLOSED" {
        return Ok(crate::native_sources::reply(observed));
    }
    let (snapshot, work_sets) = readiness_inputs(&executor, &root, &task, &spec).await?;
    let action = ReadyProvider {
        close: true,
        snapshot,
        work_sets,
        ..ready.clone()
    };
    let launch = run(close_key, spec.close_argv(), action).await;
    // Even an ambiguous or nonzero exit can follow a delivered provider effect.
    let after = read("after");
    run(after.clone(), spec.view_argv(), ready).await?;
    match reconcile(after).await {
        Ok(result) => Ok(crate::native_sources::reply(result)),
        Err(error) => {
            launch?;
            Err(error)
        }
    }
}

impl crate::native_sessions::NativeHost {
    /// Tick the ready provider actions from the ordinary task driver. Results are
    /// projected from the command journal on every re-entry, including recovery.
    pub(super) fn drive_ready_outcomes<'a>(
        &'a self,
        task: &'a str,
        owner: &'a cortex_core::ownership::OwnerEpoch,
    ) -> futures::future::BoxFuture<'a, CoreResult<()>> {
        // Keep the command supervisor's future out of the scheduler's state
        // machine, including the branches that handle only sprint planning.
        Box::pin(self.poll_ready_outcomes(task, owner))
    }

    async fn poll_ready_outcomes(
        &self,
        task: &str,
        owner: &cortex_core::ownership::OwnerEpoch,
    ) -> CoreResult<()> {
        let t = task.to_owned();
        let candidates = recv(self.executor.read(move |db| {
            let mut candidates = Vec::new();
            for spec in outcome::specs(db, &t)? {
                if outcome::awaiting_provider(db, &t, &spec)? {
                    candidates.push(spec);
                }
            }
            Ok(candidates)
        })?)
        .await?;
        if candidates.is_empty() {
            return Ok(());
        }
        let root = self
            .execution_checkout(task, owner)
            .await?
            .path()
            .to_path_buf();
        for spec in candidates {
            let (snapshot, sets) = readiness_inputs(&self.executor, &root, task, &spec).await?;
            let (t, id) = (task.to_owned(), spec.id.clone());
            let o = owner.clone();
            let probe_spec = spec.clone();
            let (ready, source) = recv(self.executor.write(move |db| {
                cortex_core::ownership::check_tx(db, &t, &o)?;
                let ready = outcome::status(db, &t, &id, &snapshot, &sets)?;
                if ready["state"] == "review_pending" {
                    if let Some(event) = ready["execution_event"].as_i64() {
                        lifecycle::outcome_review::refresh_tx(
                            db,
                            &t,
                            &probe_spec,
                            &snapshot,
                            event,
                        )?;
                    }
                }
                Ok((
                    ready,
                    outcome::owner_context(db, &t)?.map(|(event, _)| event),
                ))
            })?)
            .await?;
            let Some(source) = source else {
                continue;
            };
            if !matches!(
                ready["state"].as_str(),
                Some("ready" | "reconciliation_required")
            ) {
                continue;
            }
            let request = json!({"outcome":spec.id,"apply":true,"request_key":crate::native_effects::identity()?});
            let (t, o, id) = (task.to_owned(), owner.clone(), spec.id.clone());
            let credential = recv(
                self.executor
                    .write(move |db| channels::issue_outcome_provider_tx(db, &t, &o, &id))?,
            )
            .await?;
            let executor = self.executor.clone();
            let commands = self.commands.clone();
            let permissions = self.permissions.read().unwrap().clone();
            let notify = self.capacity_changed.clone();
            let (t, o, root) = (task.to_owned(), owner.clone(), root.clone());
            let event = ready["evidence"]["execution_event"].as_i64();
            tokio::spawn(async move {
                let effect = execute_outcome(
                    executor.clone(),
                    credential.clone(),
                    root,
                    permissions,
                    Vec::new(),
                    commands,
                    request,
                )
                .await;
                let code = effect.as_ref().err().map(|error| error.code());
                let _ = async {
                    recv(executor.write(move |db| {
                        channels::revoke_tx(db,&credential.channel_id)?;
                        db.execute("UPDATE delegation_provisioning SET step='terminated',status='terminated',updated_at=?
                            WHERE task_id=? AND channel_id=? AND role_id='outcome-provider'",
                            (cortex_core::now(),&t,&credential.channel_id))?;
                        if cortex_core::ownership::check_tx(db,&t,&o).is_ok() {
                            if let Some(code) = code {
                                if code != "outcome_action_in_flight" {
                                    lifecycle::event_tx(db,&t,"OUTCOME_PROVIDER_ERROR",json!({
                                        "outcome":spec.id,"source_event":source,"execution_event":event,"code":code,
                                    }))?;
                                }
                            }
                        }
                        Ok(())
                    })?).await
                }.await;
                notify.notify_waiters();
            });
        }
        Ok(())
    }
}

async fn ready_owner(
    executor: &Arc<StoreExecutor>,
    credential: &Credential,
    task: &str,
    spec: &outcome::Spec,
    binding: &str,
    request_key: &str,
    permissions: Option<Arc<dyn ClientPermissions>>,
) -> CoreResult<i64> {
    let (t, s, b) = (task.to_owned(), spec.clone(), binding.to_owned());
    let (authorized, incoming, context, mode, ru) = recv(executor.read(move |db| {
        let authorized = outcome::authorization(db, &t, &s, &b)?;
        let sessions = db
            .prepare(
                "SELECT session_id FROM acp_host_sessions WHERE task_id=?
            AND json_extract(client_info,'$.name')='cortex-rust-acp' LIMIT 2",
            )?
            .query_map([&t], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        if sessions.len() > 1 {
            return Err(CoreError::Refused("incoming_session_binding_conflict"));
        }
        Ok((
            authorized,
            sessions.into_iter().next(),
            outcome::owner_context(db, &t)?.map(|(id, _)| id),
            access::current(db, &t)?,
            lifecycle::domain::task_language_tx(db, &t)? == "ru",
        ))
    })?)
    .await?;
    if let Some(id) = authorized {
        return Ok(id);
    }
    let context = context.ok_or(CoreError::Refused("outcome_owner_authorization_required"))?;
    let target = format!(
        "https://github.com/{}/issues/{}",
        spec.repository, spec.issue
    );
    let title = if ru {
        format!("Разрешить закрыть проверенную задачу GitHub {target}?")
    } else {
        format!("Allow closing verified GitHub issue {target}?")
    };
    let card = json!({"toolCall":{"toolCallId":request_key,"kind":"execute","title":title,
        "rawInput":{"argv":spec.close_argv(),"provider_issue":target,"outcome":spec.id}},
        "options":cortex_engine::permission::one_shot_options(ru)});
    let details = crate::native_owner_decisions::details(
        &card,
        "Cortex",
        "outcome_ready_issue_close",
        &mode,
        false,
    );
    use crate::native_owner_decisions::Owner;
    match crate::native_owner_decisions::ask(
        executor,
        credential,
        permissions,
        incoming,
        request_key,
        &card,
        details,
    )
    .await?
    {
        Owner::Allowed => {}
        Owner::Denied => return Err(CoreError::Refused("outcome_owner_denied")),
        Owner::Withdrawn(_) | Owner::Unavailable => {
            return Err(CoreError::Refused("outcome_owner_authorization_required"))
        }
    }
    let (t, s, b, c, k) = (
        task.to_owned(),
        spec.clone(),
        binding.to_owned(),
        credential.clone(),
        request_key.to_owned(),
    );
    recv(executor.write(move |db| {
        let identity = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
        if identity.task != t
            || identity.role != "outcome-provider"
            || access::current(db, &t)? != mode
            || outcome::owner_context(db, &t)?.map(|(id, _)| id) != Some(context)
        {
            return Err(CoreError::Refused("outcome_owner_authorization_required"));
        }
        lifecycle::event_tx(
            db,
            &t,
            "OUTCOME_OWNER_CONFIRMED",
            json!({
                "outcome":s.id,"binding":b,"repository":s.repository,"issue":s.issue,
                "source_context":context,"channel_id":c.channel_id,"request_key":k,
            }),
        )
    })?)
    .await
}

#[cfg(test)]
mod admission_timeout_reply_tests {
    use super::*;
    use cortex_core::{lifecycle::TaskMachine, ProjectKey, StoreChannel};
    use std::{os::unix::fs::DirBuilderExt, time::Duration};

    /// Owner stores 2026-12-11: launch admission timed out under memory pressure and
    /// the settled no-launch reply of a direct outside_command and of a rerouted
    /// command_run carried no guidance, so workers retried back to back. The reply
    /// and its retained receipt now say that nothing ran and how to retry.
    #[tokio::test]
    async fn admission_timeout_reply_says_nothing_ran_and_how_to_retry() {
        no_launch_receipts(false).await;
    }

    #[tokio::test]
    async fn unavailable_placement_refuses_heavy_host_commands_before_launch() {
        no_launch_receipts(true).await;
    }

    async fn no_launch_receipts(managed: bool) {
        use crate::native_command_scope::{Placement, OUTSIDE_PLACEMENT_FIXTURE};

        for (key, rerouted) in [
            ("direct-host", None),
            (
                "rerouted-run",
                Some(json!({"reason":"sandbox_unavailable","from":"command_run"})),
            ),
        ] {
            let root = std::env::temp_dir().join(format!(
                "cortex-admission-{}",
                crate::native_effects::identity().unwrap()
            ));
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&root)
                .unwrap();
            let executor = Arc::new(
                StoreExecutor::open(ProjectKey::new(&root, StoreChannel::Dev).unwrap()).unwrap(),
            );
            let credential = recv(
                executor
                    .publication(move |store| {
                        let owner =
                            TaskMachine::new(store).create("t", "admission fixture", "owner")?;
                        store.write(|db| {
                            db.execute(
                                "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'",
                                [],
                            )?;
                            let c = channels::issue_tx(
                                db,
                                "t",
                                &owner,
                                channels::Principal::Coordinator,
                            )?;
                            channels::bind_session_tx(db, &c, "fixture-session")?;
                            access::switch_tx(db, "t", "auto", "fixture-auto", "acp_set_mode")?;
                            db.execute(
                                "INSERT INTO runtime_requests VALUES ('t',?,?,'outside_command','fixture',?)",
                                (
                                    key,
                                    &c.channel_id,
                                    json!({"complete":false,"mode":"auto"}).to_string(),
                                ),
                            )?;
                            Ok(c)
                        })
                    })
                    .unwrap(),
            )
            .await
            .unwrap();
            let namespace = format!("cortex.test.{}", crate::native_effects::identity().unwrap());
            // Only non-memory contention consumes the admission budget.
            let held = (!managed)
                .then(|| crate::native_resources::hold_command_contention_for_test(&namespace));
            let args = if managed {
                json!({"argv":["/bin/sh","-c","touch effect; exec cargo test"],"request_key":key})
            } else {
                json!({"argv":["/usr/bin/touch","effect"],"request_key":key})
            };
            let monitor = monitor_outside_command(
                executor.clone(),
                credential.clone(),
                crate::native_commands::Running::default(),
                root.clone(),
                args,
                "auto".into(),
                rerouted.clone(),
                false,
                crate::native_commands::OutsideWait {
                    dispatch_approval: None,
                    started: None,
                    wire_cancel: None,
                    rule: "outside_command".into(),
                    decider: "mode:auto".into(),
                },
                "t".into(),
            );
            let reply = tokio::time::timeout(
                Duration::from_secs(20),
                OUTSIDE_PLACEMENT_FIXTURE.scope(
                    Placement::fixture(
                        managed.then_some("/app.slice/cortex-workspace.service"),
                        false,
                    ),
                    crate::native_resources::COMMAND_NAMESPACE_FIXTURE.scope(
                        namespace,
                        crate::native_resources::COMMAND_ADMISSION_BOUND_FIXTURE
                            .scope(Duration::from_millis(400), monitor),
                    ),
                ),
            )
            .await
            .unwrap()
            .unwrap();
            drop(held);
            assert!(!root.join("effect").exists(), "{key}");
            // The settled no-launch receipt is kept as the reply ...
            assert_eq!(reply["settled"], true, "{key}: {reply}");
            assert_eq!(reply["launched"], false);
            assert_eq!(reply["failure"], "command_not_started");
            assert_eq!(reply["outcome"], "not_started");
            let message = reply["message"].as_str().unwrap();
            assert!(message.contains("No command payload ran"), "{message}");
            assert!(message.contains("fresh request_key"));
            if managed {
                assert_eq!(
                    reply["cause"],
                    crate::native_command_scope::PLACEMENT_UNAVAILABLE
                );
                assert!(message.contains("isolated placement is available"));
                assert!(!message.contains("memory pressure or launch contention"));
            } else {
                assert_eq!(reply["cause"], "command_admission_timeout");
                assert!(message.contains("memory pressure or launch contention"));
                assert!(message.contains("limits section"));
            }
            assert_eq!(reply["retry_request_key"], "fresh");
            let c = credential.clone();
            let (identity, process_events, receipts) = recv(
                executor
                    .read(move |db| {
                        let identity = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
                        let event_count = |kind| {
                            db.query_row(
                                "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type=?",
                                [kind],
                                |row| row.get::<_, i64>(0),
                            )
                        };
                        Ok((
                            identity,
                            event_count("NATIVE_COMMAND_PROCESS")?,
                            event_count("NATIVE_COMMAND_FINISHED")?,
                        ))
                    })
                    .unwrap(),
            )
            .await
            .unwrap();
            assert_eq!((process_events, receipts), (0, 1));
            if managed {
                // Refusing a substantial payload does not disable light work or
                // hold the shared launch cycle after refusal.
                crate::native_resources::command_channel(
                    &executor,
                    &identity,
                    &["/usr/bin/cat".to_owned()],
                    &Placement::fixture(Some("/app.slice/cortex-workspace.service"), false),
                    None,
                    None,
                    None,
                    || async { Ok(()) },
                )
                .await
                .unwrap();
            }
            // A repeated delivery of the same request is answered from this retained
            // receipt, guidance included.
            let retained = recv(
                executor
                    .read(move |db| {
                        let raw: String = db.query_row(
                            "SELECT result_json FROM runtime_requests WHERE task_id='t' AND request_key=?",
                            [key],
                            |r| r.get(0),
                        )?;
                        Ok(serde_json::from_str::<Value>(&raw)?)
                    })
                    .unwrap(),
            )
            .await
            .unwrap();
            assert_eq!(retained["settled"], true);
            assert_eq!(retained["reply"]["structuredContent"], reply);
            assert_eq!(retained["reply"]["isError"], false);
            assert_eq!(
                serde_json::from_str::<Value>(
                    retained["reply"]["content"][0]["text"].as_str().unwrap()
                )
                .unwrap()["message"],
                reply["message"]
            );
            tokio::task::spawn_blocking(move || drop(executor))
                .await
                .unwrap();
            let _ = std::fs::remove_dir_all(&root);
        }
    }
}
