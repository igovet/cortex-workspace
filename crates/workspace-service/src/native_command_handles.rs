//! Durable supervisor attachment, output settlement and safe owner-stop routing.
use crate::{
    native_command_supervisor::{self as supervisor, Spec, StopReason},
    native_commands::{self, Running},
    native_owner_controls::requested_stop,
};
use cortex_core::{
    access,
    channels::{self, Credential, Identity},
    lifecycle,
    store::{executor::StoreExecutor, CommandObservationEvent, FileRecordedExit},
    CoreError, CoreResult, Store,
};
use serde_json::{json, Value};
use std::{
    fs::OpenOptions, io::Read, os::unix::fs::OpenOptionsExt, path::PathBuf, process::Stdio,
    sync::Arc, time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::watch,
};
#[path = "native_legacy_command_boot.rs"]
mod legacy_command_boot;

async fn recv<T>(r: tokio::sync::oneshot::Receiver<CoreResult<T>>) -> CoreResult<T> {
    r.await
        .map_err(|_| CoreError::Refused("native_host_closed"))?
}
/// The cause of a store-side refusal before the payload was released.
fn store_cause(e: &CoreError) -> String {
    match e.code() {
        "busy" | "scheduler_owner_busy" => "store_busy".into(),
        "storage_unavailable" => "store_unavailable".into(),
        code => format!("refused:{code}"),
    }
}
/// A supervisor's preparation failure code, accepted only in its fixed vocabulary.
fn launch_cause(failed: &str) -> String {
    let code = |s: &str| {
        !s.is_empty()
            && s.len() <= 64
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b':')
    };
    if code(failed) {
        failed.into()
    } else {
        "sandbox_preparation_failed".into()
    }
}
fn directory(store: &Store, task: &str) -> PathBuf {
    store.key().directory().join(task).join(".native-output")
}

/// Only this evidence permits automatic host routing after a sandbox attempt.
/// It is written after an explicit launcher failure on the supervisor's private
/// control pipe, before the final `go`. Payload stdout/stderr never reach it.
pub(super) const PRESTART_LAUNCHER_FAILURE: &str = "supervisor_launcher_failed_before_release";

/// Automatic launch attempts after the first, for a preparation that failed before the
/// payload was released.
const LAUNCH_RETRIES: u32 = 2;
/// Transient preparation failures that provably precede the payload release: a failed
/// supervisor spawn or a preparation I/O error (a permission refusal is not transient).
fn prestart_retryable(cause: Option<&str>) -> bool {
    cause.is_some_and(|c| {
        c == "supervisor_spawn_failed"
            // A concurrent writer touched a hard-linked file during detachment: the next
            // preparation rescans the checkout and detaches the current versions.
            || matches!(
                c,
                "sandbox_unavailable:command_hardlink_changed"
                    | "sandbox_unavailable:command_hardlink_materialization_timeout"
            )
            || (c.starts_with("preparation_io_") && c != "preparation_io_PermissionDenied")
    })
}
fn launcher_failure(cause: Option<&str>) -> bool {
    matches!(
        cause,
        Some(
            "sandbox_unavailable:landlock_unavailable"
                | "sandbox_unavailable:landlock_launch_failed"
                | "sandbox_unavailable:landlock_probe_failed"
                | "sandbox_unavailable:setup_timeout"
        )
    )
}

/// Output signatures consistent with a refused nested user namespace. Because a
/// payload can print these strings itself, matches are diagnostic only and never
/// establish why a run failed or that it had no effects.
const NESTED_SANDBOX_DENIALS: &[&str] = &[
    "bwrap: No permissions to cre",
    "bwrap: setting up uid map: Permission denied",
    "bwrap: Creating new namespace failed",
    "unshare: unshare failed: Operation not permitted",
    "cannot clone: Operation not permitted",
    "No usable sandbox!",
];

/// Advisory hint for output consistent with a refused nested sandbox.
pub(super) fn nested_sandbox_hint(profile: &str, output: &[&[u8]]) -> Option<Value> {
    let signature = NESTED_SANDBOX_DENIALS.iter().find(|s| {
        output
            .iter()
            .any(|chunk| chunk.windows(s.len()).any(|w| w == s.as_bytes()))
    })?;
    let host_command_available = matches!(
        profile,
        "development" | "guarded" | "auto" | "read_only" | "worktree_read_only" | "codex_scratch"
    );
    Some(json!({
        "code": "nested_sandbox_denied",
        "signature": signature,
        "explanation": "The output matches a known nested-sandbox denial. It does not prove that the command had no effects.",
        "outside_command": if host_command_available { "offered" } else { "not_offered" },
        "next": if host_command_available {
            "Check the receipt and current state for prior effects. If the operation still needs host access, use a separate outside_command with the exact argv and cwd. Development and Guarded ask the owner, and Auto authorizes the host command directly."
        } else {
            "Inspect this operation’s receipt and consult the current channel’s tool catalogue for the available host operations."
        },
    }))
}
/// Output signatures of a privileged program (`sudo`, `pkexec`, `doas`) refused root
/// inside the command sandbox, which runs with no_new_privs and nosuid mounts.
const PRIVILEGE_DENIALS: &[&str] = &[
    "\"no new privileges\" flag is set",
    "sudo: effective uid is not 0",
    "pkexec must be setuid root",
    "doas: not installed setuid",
];

/// Advisory hint for output consistent with a privileged program refused in the sandbox.
pub(super) fn privilege_hint(profile: &str, output: &[&[u8]]) -> Option<Value> {
    let signature = PRIVILEGE_DENIALS.iter().find(|s| {
        output
            .iter()
            .any(|chunk| chunk.windows(s.len()).any(|w| w == s.as_bytes()))
    })?;
    let writer = matches!(profile, "development" | "guarded" | "auto");
    Some(json!({
        "code": "privilege_refused_in_sandbox",
        "signature": signature,
        "explanation": "The output matches a known refusal of privileges inside the sandbox. It does not prove that the command had no effects.",
        "next": if writer {
            "The runtime does not replay this command on the host. Check for prior effects before considering a separate outside_command request under its normal authorization rules."
        } else {
            "This role cannot run privileged commands: report the check as not run with this blocker, or leave it to a writing specialist."
        },
    }))
}
/// A write below `.cortex` or `.cortex-dev` that the command view refused. Guarded and
/// Development keep those directories read-only for shell commands: a command cannot
/// pause for a per-write owner prompt. The file tools can, so they are the route.
pub(super) fn cortex_store_hint(mode: &str, argv: &Value, output: &[&[u8]]) -> Option<Value> {
    if mode == "auto" || mode == "read_only" {
        return None;
    }
    let has = |chunk: &[u8], needle: &[u8]| chunk.windows(needle.len()).any(|w| w == needle);
    let read_only = output
        .iter()
        .any(|c| has(c, b"Read-only file system") || has(c, b"Permission denied"));
    let named = argv.to_string().contains(".cortex") || output.iter().any(|c| has(c, b".cortex"));
    (read_only && named).then(|| json!({
        "code": "cortex_store_read_only_for_commands",
        "explanation": "In this access mode .cortex and .cortex-dev are read-only inside shell commands; the live store files are read-only in every mode.",
        "next": "Use project_write or project_edit for .cortex files; the runtime will ask the owner. Do not retry the shell write.",
    }))
}
/// A program the command (or a script it ran) could not find: the supervisor's
/// `cortex: execvp NAME: No such file or directory`, or exit 127 with a shell's or `env`'s
/// "not found". The program is named only when it is a plain short name.
pub(super) fn missing_program_hint(exit_code: Option<i64>, output: &[&[u8]]) -> Option<Value> {
    let text: String = output
        .iter()
        .map(|chunk| String::from_utf8_lossy(chunk))
        .collect();
    let plain = |name: &str| {
        let name = name
            .trim()
            .trim_matches(|c| c == '\'' || c == '"' || c == '`');
        (!name.is_empty()
            && name.len() <= 64
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._+-/".contains(&b)))
        .then(|| name.to_owned())
    };
    let execvp = text.lines().find_map(|line| {
        line.trim()
            .strip_prefix("cortex: execvp ")?
            .strip_suffix(": No such file or directory")
            .map(|name| plain(name))
    });
    let program = match execvp {
        Some(name) => name,
        None if exit_code == Some(127) => {
            let found = text.lines().rev().find_map(|line| {
                let line = line.trim();
                let head = line
                    .strip_suffix(": command not found")
                    .or_else(|| line.strip_suffix(": not found"))
                    .or_else(|| {
                        // Only `env` reports a missing program this way; a missing file
                        // named by any other program is not a missing program.
                        let head = line.strip_suffix(": No such file or directory")?;
                        let (tool, _) = head.split_once(": ")?;
                        (tool == "env" || tool.ends_with("/env")).then_some(head)
                    })?;
                Some(head.rsplit(": ").next().and_then(plain))
            })?;
            found
        }
        None => return None,
    };
    Some(json!({
        "code": "program_not_found",
        "program": program,
        "explanation": "The program was not found on the command search path: the project's .venv/bin, venv/bin and node_modules/.bin, then the owner's tool search path (their shell's PATH, folders they added, the existing usual per-user tool folders such as ~/.local/bin, ~/.cargo/bin and the default nvm, fnm or Volta Node, then the system folders). It is not installed where commands look, so repeating the command will not change it.",
        "next": "Use the project's own copy if it has one (for example a node_modules/.bin tool), or report the check as not run with this blocker; the owner can add the program's folder under Diagnostics > Tool search path.",
    }))
}
fn leaf<'a>(h: &'a Value, field: &str) -> CoreResult<&'a str> {
    let name = h[field]
        .as_str()
        .ok_or(CoreError::Refused("invalid_command_handle"))?;
    if name.contains('/') || name.contains("..") || name.is_empty() {
        return Err(CoreError::Refused("invalid_command_handle"));
    }
    Ok(name)
}
pub(super) fn observe(dir: &std::path::Path, h: &Value) -> CoreResult<Value> {
    observe_process(dir, h, supervisor::identity)
}

fn bound_status(dir: &std::path::Path, h: &Value) -> CoreResult<Value> {
    let mut status = supervisor::status(&dir.join(leaf(h, "status")?))?;
    if status["ref"] != h["reference"]
        || status["supervisor"] != h["identity"]
        || !h["identity"].is_object()
    {
        return Err(CoreError::Refused("command_handle_identity_mismatch"));
    }
    if status["state"] == "finished" && !terminal_status_complete(&status, h) {
        return Err(CoreError::Refused("command_status_incomplete"));
    }
    // Older supervisors used owner_stopped for every marker. Never infer
    // ownership from a terminal label alone, including after reattachment.
    for field in ["failure", "cause"] {
        if status[field] == "owner_stopped" {
            let reason = leaf(h, "stop").ok().and_then(|name| {
                supervisor::stop_reason(&dir.join(name), h["reference"].as_str()?, &h["identity"])
            });
            status[field] = json!(reason.unwrap_or(StopReason::StopOriginUnknown).code());
        }
    }
    Ok(status)
}

fn terminal_status_complete(status: &Value, h: &Value) -> bool {
    if h["profile"] == "outside_confirmed" {
        if status["launched"] == false {
            return status["exit_code"].is_null()
                && status["signal"].is_null()
                && status["failure"].is_string()
                && status["output_complete"] == false;
        }
        if status["launched"] != true
            || !status["output_complete"].is_boolean()
            || (status["output_complete"] == false && status["failure"].is_null())
        {
            return false;
        }
    }
    status
        .get("exit_code")
        .is_some_and(|v| v.is_null() || v.is_i64())
        && status
            .get("signal")
            .is_some_and(|v| v.is_null() || v.is_i64())
        && status
            .get("failure")
            .is_some_and(|v| v.is_null() || v.is_string())
}

fn observe_process(
    dir: &std::path::Path,
    h: &Value,
    identity: impl FnOnce(u32) -> Option<Value>,
) -> CoreResult<Value> {
    let mut status = bound_status(dir, h)?;
    if status["state"] != "finished" {
        let pid = h["identity"]["pid"]
            .as_u64()
            .and_then(|p| u32::try_from(p).ok())
            .ok_or(CoreError::Refused("invalid_command_handle"))?;
        if identity(pid).as_ref() != Some(&h["identity"]) {
            // The supervisor may have published its terminal status and exited
            // between the first status read and the process identity check.
            status = bound_status(dir, h)?;
            if status["state"] != "finished" {
                return Err(CoreError::Refused("command_outcome_unknown"));
            }
        }
    }
    if !matches!(status["state"].as_str(), Some("ready" | "finished")) {
        return Err(CoreError::Refused("invalid_command_handle"));
    }
    Ok(status)
}
struct StopOnDrop {
    dir: PathBuf,
    handle: Value,
}
impl Drop for StopOnDrop {
    fn drop(&mut self) {
        if observe(&self.dir, &self.handle).is_ok_and(|s| s["state"] != "finished") {
            let _ = stop(&self.dir, &self.handle, StopReason::RuntimeStopped);
        }
    }
}
/// Armed while a launch has not yet released its payload. A call dropped before the
/// release (for example when its session ends) settles the receipt as not started;
/// the write is queued on the store executor and needs no awaiting caller.
struct Unreleased {
    ex: Option<Arc<StoreExecutor>>,
    task: String,
    actor: String,
    key: String,
    reference: String,
}
impl Drop for Unreleased {
    fn drop(&mut self) {
        if let Some(ex) = self.ex.take() {
            let (t, a, k, r) = (
                self.task.clone(),
                self.actor.clone(),
                self.key.clone(),
                self.reference.clone(),
            );
            let _ = ex.write(move |db| {
                native_commands::settle_unrecorded_tx(
                    db,
                    &t,
                    &a,
                    &k,
                    Some(&r),
                    "command_not_started",
                    None,
                    "payload_never_released",
                    Some("call_ended_before_release"),
                    &Value::Null,
                )
            });
        }
    }
}
pub(super) fn stop(dir: &std::path::Path, h: &Value, reason: StopReason) -> CoreResult<()> {
    // No PID signalling from a recovered observer. Publish a complete marker
    // atomically and never replace the first reason with a later request.
    let path = dir.join(leaf(h, "stop")?);
    if path.symlink_metadata().is_ok() {
        return Ok(());
    }
    let pending = dir.join(format!(".stop-{}", crate::native_effects::identity()?));
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&pending)?;
    let result = (|| {
        serde_json::to_writer(
            &file,
            &json!({
                "reference":h["reference"],"supervisor":h["identity"],"reason":reason.code()
            }),
        )?;
        file.sync_all()?;
        let name = |path: &std::path::Path| {
            std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
                .map_err(|_| CoreError::Refused("invalid_command_handle"))
        };
        let source = name(&pending)?;
        let target = name(&path)?;
        if unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                source.as_ptr(),
                libc::AT_FDCWD,
                target.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        } != 0
        {
            return Err(CoreError::Io(std::io::Error::last_os_error()));
        }
        cortex_core::store::locks::sync_directory(dir)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(pending);
    }
    match result {
        Err(CoreError::Io(e)) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        other => other,
    }
}
#[derive(Clone)]
pub(super) struct ScopedAuthority {
    pub identity: Identity,
    pub root: PathBuf,
    pub scopes: Vec<String>,
}

impl ScopedAuthority {
    pub(super) fn check(
        &self,
        db: &rusqlite::Transaction<'_>,
        current: &Identity,
    ) -> CoreResult<()> {
        self.check_released(db, current, None)
    }

    fn check_released(
        &self,
        db: &rusqlite::Transaction<'_>,
        current: &Identity,
        released: Option<&str>,
    ) -> CoreResult<()> {
        if current != &self.identity
            || native_commands::scoped_command_authority(db, current, &self.root, released)?
                != self.scopes
        {
            return Err(CoreError::Refused("channel_or_access_changed"));
        }
        Ok(())
    }
}

/// How often a running command's authority is confirmed (the supervisor lease is 2 s).
const AUTHORITY_POLL: Duration = Duration::from_millis(250);

enum AuthorityPhase {
    Preparation,
    Release,
    Running,
}

async fn authorize(
    ex: &StoreExecutor,
    c: &Credential,
    mode: &str,
    denied: &[String],
    readonly: bool,
    reference: &str,
    phase: AuthorityPhase,
    scoped: Option<&ScopedAuthority>,
) -> CoreResult<()> {
    let c = c.clone();
    // Only a running, unscoped reader needs channel authentication alone.
    // A fresh WAL snapshot observes committed revocations without waiting for
    // unrelated writes. Keep both launch checks ordered on the writer.
    if matches!(phase, AuthorityPhase::Running) && readonly && scoped.is_none() {
        return recv(ex.read(move |db| {
            channels::authenticate(db, &c.channel_id, c.secret(), true).map(|_| ())
        })?)
        .await;
    }
    let preparation = matches!(phase, AuthorityPhase::Preparation);
    let mode = mode.to_owned();
    let denied = denied.to_vec();
    let r = reference.to_owned();
    let scoped = scoped.cloned();
    recv(ex.write(move |db| {
        let i = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
        // A running read-only command cannot write, so owner write denials and
        // access-mode changes made for other work never revoke it; only the
        // channel authentication above and a scoped authority do.
        let unrelated = readonly && !preparation;
        if !unrelated
            && (access::current(db, &i.task)? != mode
                || native_commands::denials(db, &i.task)? != denied)
        {
            return Err(CoreError::Refused("access_changed"));
        }
        let released = (!preparation).then_some(r.as_str());
        if let Some(authority) = &scoped {
            authority.check_released(db, &i, released)?;
        } else if !readonly {
            crate::native_project::writable_for_command(db, &i, None, released)?;
        }
        if preparation {
            lifecycle::event_tx(
                db,
                &i.task,
                "NATIVE_COMMAND_PREPARATION",
                json!({"ref":r,"possible":true,"preparation":true}),
            )?;
        }
        Ok(())
    })?)
    .await
}
/// Where a command's complete "before" listing is kept while it runs, so a restart that
/// loses its observer can still give it a change record.
fn before_sidecar(dir: &std::path::Path, status_file: &str) -> PathBuf {
    dir.join(format!("{status_file}.before"))
}
/// Whole-run change record of a finished command whose observer is gone, when its
/// persisted "before" listing allows one. The sidecar is consumed either way.
async fn recovered_changes(dir: &std::path::Path, h: &Value) -> Option<Value> {
    if h["profile"] == "read_only" || h["checkout"].is_object() {
        return None;
    }
    let sidecar = before_sidecar(dir, leaf(h, "status").ok()?);
    let record = crate::native_change_set::record_recovered(&sidecar).await;
    let _ = std::fs::remove_file(&sidecar);
    record
}
pub(super) fn settle(
    store: &Store,
    task: &str,
    actor: &str,
    key: &str,
    h: &Value,
    status: &Value,
    revision: Option<String>,
    changes: Option<Value>,
    work_set: Option<(&str, &[String], &str, &str)>,
) -> CoreResult<Value> {
    settle_observed(
        store, task, actor, key, h, status, revision, changes, work_set, false,
    )
}

fn settle_observed(
    store: &Store,
    task: &str,
    actor: &str,
    key: &str,
    h: &Value,
    status: &Value,
    revision: Option<String>,
    changes: Option<Value>,
    work_set: Option<(&str, &[String], &str, &str)>,
    live: bool,
) -> CoreResult<Value> {
    let settle_started = std::time::Instant::now();
    let dir = directory(store, task);
    let filename = leaf(h, "output")?;
    let mut file = cortex_core::store::locks::open_private(&dir.join(filename), false, false)?;
    let fingerprints = crate::native_output_index::fingerprint(&mut file)?;
    let size = fingerprints.size;
    if status["hash"] != fingerprints.sha256
        || status["byte_count"] != size
        || status["state"] != "finished"
    {
        return Err(CoreError::Refused("output_integrity_mismatch"));
    }
    use std::io::{Seek, SeekFrom};
    file.seek(SeekFrom::Start(0))?;
    let mut prefix = Vec::new();
    (&mut file).take(65536).read_to_end(&mut prefix)?;
    // Errors usually come last: also look at the retained tail for the hint.
    let mut tail = Vec::new();
    if size > 65536 {
        file.seek(SeekFrom::Start(size.saturating_sub(65536).max(65536)))?;
        file.take(65536).read_to_end(&mut tail)?;
    }
    let code = status["exit_code"].as_i64();
    let signal = status["signal"].as_i64();
    let current = match h.get("checkout") {
        Some(binding) => crate::native_project::retained_checkout_matches(store, task, binding)?,
        None => true,
    };
    let revision = revision.filter(|_| current);
    let failure = if current {
        status["failure"].as_str().map(str::to_owned)
    } else {
        Some("worktree_binding_invalid".to_owned())
    };
    let safe_argv = h["argv"]
        .as_array()
        .map(|argv| {
            Value::Array(
                argv.iter()
                    .map(|arg| {
                        arg.as_str().map_or_else(
                            || arg.clone(),
                            |text| json!(crate::machine::redact_display_text(text)),
                        )
                    })
                    .collect(),
            )
        })
        .unwrap_or_else(|| h["argv"].clone());
    let safe_output = crate::machine::redact_display_text(&String::from_utf8_lossy(&prefix));
    let mut value = json!({"tool_call_ref":h["reference"],"argv":safe_argv,"cwd":h["cwd"],
        "profile":h["profile"],"access_mode":h["mode"],"revision_digest":revision,
        "exit_code":code,"signal":signal,"failure":failure,"settled":true,
        "complete":failure.is_none()&&code.is_some(),"output":safe_output,
        "output_truncated":size>65536,"byte_count":size,"large_output_id":h["id"]});
    let outside = h["profile"] == "outside_confirmed";
    let late = if outside {
        value["wait_supported"] = h["wait_supported"].clone();
        value["launched"] = status["launched"].clone();
        value["output_complete"] = status["output_complete"].clone();
        if h["rerouted"].is_object() {
            value["rerouted"] = h["rerouted"].clone();
        }
        for field in ["cause", "sudo_prompts"] {
            if !status[field].is_null() {
                value[field] = status[field].clone();
            }
        }
        if status["launched"] == false {
            value["outcome"] = json!("not_started");
        }
        if status["late"].is_object() {
            let filename = leaf(h, "late")?;
            let id = leaf(h, "late_id")?;
            let mut file =
                cortex_core::store::locks::open_private(&dir.join(filename), false, false)?;
            let late = crate::native_output_index::fingerprint(&mut file)?;
            if status["late"]["hash"] != late.sha256 || status["late"]["byte_count"] != late.size {
                return Err(CoreError::Refused("output_integrity_mismatch"));
            }
            value["late_output_id"] = json!(id);
            Some((filename, id, late))
        } else {
            None
        }
    } else {
        if status["launched"] == false {
            value["outcome"] = json!("not_started");
            value["launched"] = json!(false);
            value["cause"] = status["cause"].clone();
        }
        None
    };
    if let Some(checkout) = h.get("checkout") {
        value["checkout"] = checkout.clone();
    }
    if failure.as_deref() == Some("timeout") {
        timeout_receipt(&mut value, h);
    }
    if let Some(hint) = nested_sandbox_hint(h["profile"].as_str().unwrap_or(""), &[&prefix, &tail])
    {
        value["nested_sandbox"] = hint;
    }
    if let Some(hint) = privilege_hint(h["profile"].as_str().unwrap_or(""), &[&prefix, &tail]) {
        value["sandbox_privilege"] = hint;
    }
    if let Some(hint) = missing_program_hint(code, &[&prefix, &tail]) {
        value["missing_program"] = hint;
    }
    if let Some(hint) = cortex_store_hint(
        h["mode"].as_str().unwrap_or(""),
        &h["argv"],
        &[&prefix, &tail],
    ) {
        value["cortex_store"] = hint;
    }
    let prepared_ms = settle_started.elapsed().as_millis() as u64;
    let write_requested = std::time::Instant::now();
    let observe_finish = |commit_wait_ms| {
        let mut observation = value.clone();
        observation.as_object_mut().unwrap().remove("output");
        // Diagnosis only (kept out of the reply): how long the payload ran, in ms.
        if let Some(ms) = status["process_ms"].as_u64() {
            observation["timings"] = json!({"process_ms":ms});
        }
        // Per-call phase timers (ms): admission, permission, supervisor start, process
        // wait, change listing, store queue and commit wait. Numbers under fixed names
        // only, at most `PHASE_LIMIT`, kept on the event for diagnosing stalls.
        let mut phase_ms = phase_timings(&status["phase_ms"]);
        phase_ms.insert("settle_prepare_ms".into(), json!(prepared_ms));
        phase_ms.insert("commit_wait_ms".into(), json!(commit_wait_ms));
        if !observation["timings"].is_object() {
            observation["timings"] = json!({});
        }
        for (k, v) in phase_ms {
            observation["timings"][k] = v;
        }
        // Which deliverable paths changed while it ran (`native_change_set`). A run
        // settled without its listings (recovered after a restart) has no record
        // unless it was read-only.
        let changes = changes.clone().unwrap_or_else(|| {
            if h["profile"] == "read_only"
                || h["profile"] == crate::native_command_sandbox::CODEX_SCRATCH
                || h["profile"] == crate::native_command_sandbox::WORKTREE_READ_ONLY
            {
                crate::native_change_set::unchanged("read_only")
            } else {
                crate::native_change_set::incomplete("settled_without_listing")
            }
        });
        crate::native_change_set::add(&mut observation, &changes);
        observation
    };
    let direct = live
        && h["profile"] == "read_only"
        && h["checkout"].is_null()
        && h["work_set"].is_null()
        && current
        && work_set.is_none()
        && status["work_set_observation"].is_null()
        && !outside
        && late.is_none()
        && value["complete"] == true
        && signal.is_none()
        && store.commit_exited_command_receipt(cortex_core::store::ExitedReceipt {
            task,
            channel: actor,
            request: key,
            handle: h,
            receipt: &value,
            observation: &observe_finish(write_requested.elapsed().as_millis() as u64),
            sha256: &fingerprints.sha256,
            size,
            blocks: fingerprints.blocks(),
            created_at: &cortex_core::now(),
        })?;
    let result = if direct {
        value.clone()
    } else {
        store.write(|db|{

        let commit_wait_ms = write_requested.elapsed().as_millis() as u64;
        let raw:String=db.query_row("SELECT result_json FROM runtime_requests WHERE task_id=? AND actor=? AND request_key=?",
            (task,actor,key),|r|r.get(0))?;
        let prior:Value=serde_json::from_str(&raw)?;
        if prior["settled"]==true {return Ok(prior);}
        let reference = h["reference"].as_str().ok_or(CoreError::Refused("invalid_command_handle"))?;
        if prior["handle"]!=*h || prior["tool_call_ref"] != reference {
            return Err(CoreError::Refused("command_handle_identity_mismatch"));
        }
        if native_commands::recorded_exit_tx(db, task, actor, key, reference)?.is_some() {
            return Err(CoreError::Refused("command_outcome_unknown"));
        }
        db.execute("INSERT INTO large_outputs VALUES (?,?,?,'terminal',?,?,?,?,?,?,?,?)",
            rusqlite::params![h["id"].as_str(),task,actor,fingerprints.sha256,filename,size as i64,0,code,signal.map(|s|s.to_string()),failure,cortex_core::now()])?;
        fingerprints.persist(db, h["id"].as_str().ok_or(CoreError::Refused("invalid_output"))?)?;
        if let Some((filename, id, late)) = &late {
            let truncated = status["late"]["truncated"] == true;
            let failure = if status["late"]["complete"] != true { Some("late_output_incomplete") }
                else if truncated { Some("late_output_truncated") } else { None };
            db.execute("INSERT INTO large_outputs VALUES (?,?,?,'terminal',?,?,?,?,NULL,NULL,?,?)",
                rusqlite::params![id,task,actor,late.sha256,filename,late.size as i64,truncated,failure,cortex_core::now()])?;
            late.persist(db, id)?;
        }
        let mut receipt = value.clone();
        if outside {
            for field in ["origin_attempt", "reply_deferred"] {
                if let Some(value) = prior.get(field) {
                    receipt[field] = value.clone();
                }
            }
            receipt.as_object_mut().unwrap().remove("output");
            receipt["reply"] = crate::native_sources::reply(value.clone());
        }
        db.execute("UPDATE runtime_requests SET result_json=? WHERE task_id=? AND actor=? AND request_key=?",
            (receipt.to_string(),task,actor,key))?;
        let observation = observe_finish(commit_wait_ms);
        lifecycle::event_tx(db,task,"NATIVE_COMMAND_FINISHED",json!({"receipt":{
            "channel_id":actor,"request_key":key,
            "tool_call_ref":h["reference"],"argv":value["argv"],"observation":observation}}))?;
        if outside {
            lifecycle::event_tx(db,task,"NATIVE_OUTSIDE_SETTLED",json!({"channel_id":actor,
                "operation":"outside_command","request_key":key,"mode":h["mode"],
                "allowed":true,"rule":h["rule"],"decider":h["decider"]}))?;
        }
        if current && value["complete"] == true {
            // The durable handle owns the assignment and scope. The matching
            // supervisor status carries only its two measured digests.
            let outside_scope: Option<(String, Vec<String>)> = if outside {
                serde_json::from_value(h["work_set"].clone())?
            } else { None };
            let measured: Option<[String; 2]> = serde_json::from_value(status["work_set_observation"].clone())?;
            let work_set = work_set.or_else(|| {
                let (assignment, paths) = outside_scope.as_ref()?;
                let [start, end] = measured.as_ref()?;
                Some((assignment.as_str(), paths.as_slice(), start.as_str(), end.as_str()))
            });
            if let Some((assignment, paths, start, end)) = work_set {
                lifecycle::worker_checks::record_work_set_tx(
                    db, task, h["reference"].as_str().unwrap(), assignment, paths, start, end,
                )?;
            }
        }
        crate::owner_command_output::coordinator_marker(db, task, actor, reference,
            if value["complete"] == true && code == Some(0) {"completed"} else {"failed"})?;
        Ok(value.clone())
    })?
    };
    if outside && late.is_none() {
        let _ = std::fs::remove_file(dir.join(leaf(h, "late")?));
    }
    // The persisted "before" listing is of no use once the receipt is settled.
    let _ = std::fs::remove_file(before_sidecar(&dir, leaf(h, "status")?));
    Ok(result)
}
/// At most this many phase timers are retained on one settle event.
const PHASE_LIMIT: usize = 16;
/// The phase timers of a call: only fixed-name (`*_ms`, short ASCII) unsigned numbers.
pub(super) fn phase_timings(raw: &Value) -> serde_json::Map<String, Value> {
    let mut out = serde_json::Map::new();
    if let Some(object) = raw.as_object() {
        for (name, value) in object {
            if out.len() < PHASE_LIMIT
                && name.len() <= 32
                && name.ends_with("_ms")
                && name.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
                && value.is_u64()
            {
                out.insert(name.clone(), value.clone());
            }
        }
    }
    out
}
fn unknown(store: &Store, task: &str, h: &Value) -> CoreResult<()> {
    if let Some(reference) = h["reference"].as_str() {
        if store.record_unknown_command(task, reference, &h["identity"])? {
            return Ok(());
        }
    }
    store.write(|db| {
        let seen: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?
            AND type='NATIVE_COMMAND_RECOVERED' AND json_extract(payload_json,'$.ref')=?
            AND json_extract(payload_json,'$.handle_state')='unknown')",
            (task, h["reference"].as_str()),
            |r| r.get(0),
        )?;
        if !seen {
            lifecycle::event_tx(
                db,
                task,
                "NATIVE_COMMAND_RECOVERED",
                json!({
            "ref":h["reference"],"process_identity":h["identity"],"handle_state":"unknown",
            "outcome":"unknown","replayed":false}),
            )?;
        }
        Ok(())
    })
}
#[allow(clippy::too_many_arguments)]
/// The time limit of a worker command whose call gives no `timeout_seconds`: a run that
/// hangs (observed: an integration script for 8.3 hours, a whole-project search for 30
/// minutes twice) is stopped with every process it started and settles with a
/// `timeout` receipt. An explicit `timeout_seconds` replaces it; runtime verification
/// and external-job waits keep their own deadlines.
pub(super) const DEFAULT_COMMAND_TIMEOUT_SECONDS: u64 = 20 * 60;

/// The receipt fields of a run stopped at its time limit: the limit, whether it was the
/// default, and how to give a longer run its own limit.
pub(super) fn timeout_receipt(value: &mut Value, h: &Value) {
    let limit = h["timeout_seconds"].as_u64();
    let default = h["timeout_default"] == true;
    value["timeout"] = json!({"limit_seconds":limit,"default":default});
    let limit = limit.map_or_else(|| "its time limit".to_owned(), |s| format!("{s} seconds"));
    value["message"] = json!(format!(
        "Stopped at its time limit of {limit}{}: the command and every process it started were stopped, and its output up to then is retained. A run that needs longer gets a larger timeout_seconds; a command that hung needs its cause fixed before it is rerun.",
        if default { " (the default when timeout_seconds is omitted)" } else { "" }
    ));
}

pub(super) async fn execute(
    ex: Arc<StoreExecutor>,
    c: Credential,
    running: Running,
    i: Identity,
    root: PathBuf,
    cwd: PathBuf,
    argv: Vec<String>,
    mode: String,
    readonly: bool,
    denied: Vec<String>,
    writes: Vec<PathBuf>,
    protected: Vec<PathBuf>,
    dir: PathBuf,
    output: String,
    id: String,
    reference: String,
    args: Value,
    profile: String,
    scoped: Option<ScopedAuthority>,
    operation: String,
    checkout: Option<Value>,
    work_set: Option<Vec<String>>,
    mut permit: crate::native_resources::Permit,
    fence: Option<crate::native_resources::CommandFence>,
    wire_cancel: Option<cortex_engine::broker::CommandRequest>,
    park: Option<Arc<native_commands::Park>>,
    mut phases: serde_json::Map<String, Value>,
) -> CoreResult<Value> {
    let launch = crate::native_change_set::Launch::default();
    let launch_started = std::time::Instant::now();
    let status_file = format!("{id}.status");
    let stopping = format!("{id}.stop");
    let lease = scoped.is_some() || checkout.is_some();
    // A read-only or Guarded command hides the checkout's secret files; unless its
    // grant is the whole checkout, the service's index names them (see
    // `native_sandbox::indexed_project_secrets`), so the supervisor never walks.
    let secrets = if matches!(profile.as_str(), "read_only" | "guarded") {
        let (r, w) = (root.clone(), writes.clone());
        tokio::task::spawn_blocking(move || {
            let r = r.canonicalize().ok()?;
            if w.iter()
                .any(|w| w.canonicalize().is_ok_and(|w| r.starts_with(w)))
            {
                return None;
            }
            crate::native_sandbox::indexed_project_secrets(&r).ok()
        })
        .await
        .ok()
        .flatten()
    } else {
        None
    };
    let spec = Spec {
        root: root.clone(),
        cwd: cwd.clone(),
        argv: argv.clone(),
        profile: profile.clone(),
        auto: mode == "auto",
        checkout: checkout.clone(),
        writes,
        protected,
        secrets,
        output: dir.join(&output),
        status: dir.join(&status_file),
        stop: dir.join(&stopping),
        reference: reference.clone(),
        timeout: args["timeout_seconds"]
            .as_u64()
            .unwrap_or(DEFAULT_COMMAND_TIMEOUT_SECONDS),
        launch_deadline_ns: wire_cancel
            .as_ref()
            .map(cortex_engine::broker::CommandRequest::deadline),
        outside: None,
    };
    // Until the final `go` reaches the supervisor the payload cannot start. A call
    // that fails (or is dropped) before then settles its receipt as not started.
    let mut unreleased = Unreleased {
        ex: Some(ex.clone()),
        task: i.task.clone(),
        actor: c.channel_id.clone(),
        key: args["request_key"].as_str().unwrap_or_default().to_owned(),
        reference: reference.clone(),
    };
    // Why a launch never released its payload and how long each stage took: fixed
    // reason codes and numbers only, kept on the not-started receipt and the
    // process event for diagnosis.
    let mut cause: Option<String> = None;
    let mut timings = serde_json::Map::new();
    let millis = |since: std::time::Instant| json!(since.elapsed().as_millis() as u64);
    // A plain ripgrep search is diagnostic rather than verification. Bind a
    // failed search by the independent reviewer so a retry can distinguish it
    // from a failure on different bytes. Other trivial commands stay unbound.
    let bind_review_search = operation == "command_run"
        && profile == "read_only"
        && i.stage.as_deref() == Some("review")
        && i.profile.as_deref() == Some("worker-code-reviewer")
        && argv.first().is_some_and(|program| {
            std::path::Path::new(program)
                .file_name()
                .and_then(|name| name.to_str())
                == Some("rg")
        })
        && !cortex_core::lifecycle::completion::observes_check_revision(&argv);
    // The "before" digest and the dirty-path listing for the change record run beside
    // the preparation and the payload, never ahead of its release (see
    // `native_change_set::Before`); a read-only command cannot change deliverable
    // files and lists nothing.
    let before = {
        let (digest_root, digest_argv, unscoped) = (root.clone(), argv.clone(), scoped.is_none());
        crate::native_change_set::Before::start_persisted(
            launch.clone(),
            root.clone(),
            async move {
                if bind_review_search {
                    crate::native_effects::observe_digest(digest_root)
                        .await
                        .ok()
                } else if unscoped {
                    native_commands::check_digest(digest_root, &digest_argv).await
                } else {
                    None
                }
            },
            !(readonly || scoped.is_some() || checkout.is_some()),
            Some(before_sidecar(&dir, &status_file)),
        )
    };
    let launched = async {
    let mut attempts = 0u32;
    let mut retried: Vec<String> = Vec::new();
    let (child, messages, h, input, observed_work_set) = loop {
    let attempt_result = async {
    crate::native_resources::check_wire_launch(wire_cancel.as_ref())?;
    let placement = permit.placement().cloned()
        .unwrap_or_else(|| crate::native_command_scope::Placement::select(true));
    let mut launcher = Command::from(placement.launcher(&std::env::current_exe()?));
    // Read now, so a changed tool search path applies from the next command on.
    if let Some(path) = crate::tool_path::for_commands() {
        launcher.env("PATH", path);
    }
    let spawned = std::time::Instant::now();
    let mut child = launcher
        .arg(supervisor::MODE)
        .env_remove("CORTEX_CHANNEL_SECRET")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .inspect_err(|_| cause = Some("supervisor_spawn_failed".into()))?;
    let mut input = child.stdin.take().unwrap();
    input.write_all(&serde_json::to_vec(&spec)?).await?;
    input.write_all(b"\n").await?;
    let mut messages = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut authorizing = 0u64;
    let mut h;
    let observed_work_set = loop {
        // Each preparation step is normally well under a second. Under heavy host disk
        // load (observed on 2026-11-20) one step took longer than the former 15 seconds,
        // and the command was refused as if the sandbox were unavailable. The bound stays
        // finite: a supervisor that never answers still fails closed, before any launch.
        let line = match tokio::time::timeout(Duration::from_secs(60), messages.next_line()).await {
            Err(_) => {
                cause = Some("sandbox_preparation_timeout".into());
                timings.insert("supervisor_wait_ms".into(), millis(spawned));
                return Err(CoreError::Refused("native_command_sandbox_unavailable"));
            }
            Ok(Err(e)) => {
                cause = Some("supervisor_pipe_failed".into());
                return Err(e.into());
            }
            Ok(Ok(None)) => {
                cause = Some("supervisor_exited".into());
                return Err(CoreError::Refused("native_command_sandbox_unavailable"));
            }
            Ok(Ok(Some(line))) => line,
        };
        let v: Value = serde_json::from_str(&line)?;
        if let Some(object) = v["timings"].as_object() {
            for (stage, value) in object {
                if value.is_u64() {
                    timings.insert(stage.clone(), value.clone());
                }
            }
        }
        if let Some(failed) = v["failed"].as_str() {
            cause = Some(launch_cause(failed));
            return Err(CoreError::Refused("native_command_sandbox_unavailable"));
        }
        // A prepared supervisor is holding the payload. Observe its bounded
        // inputs before checking authority and releasing the payload.
        let observed_work_set = match (v["ready"].is_object(), &work_set, &i.assignment) {
            (true, Some(paths), Some(assignment)) =>
                crate::native_work_set::observe(root.clone(), paths.clone()).await
                    .map(|start| (assignment.clone(), paths.clone(), start)),
            _ => None,
        };
        let committing = std::time::Instant::now();
        authorize(
            &ex,
            &c,
            &mode,
            &denied,
            readonly,
            &reference,
            if v["authorize"] == true {
                AuthorityPhase::Preparation
            } else {
                AuthorityPhase::Release
            },
            scoped.as_ref(),
        )
        .await
        .inspect_err(|e| cause = Some(store_cause(e)))?;
        authorizing += committing.elapsed().as_millis() as u64;
        if v["ready"].is_object() {
            if supervisor::identity(child.id().unwrap()).as_ref() != Some(&v["ready"]) {
                cause = Some("supervisor_identity_mismatch".into());
                return Err(CoreError::Refused("command_handle_identity_mismatch"));
            }
            h = json!({"reference":reference,"identity":v["ready"],"status":status_file,"stop":stopping,
                "output":output,"id":id,"argv":argv,"cwd":cwd,"profile":profile,"mode":mode,"denied":denied,
                "timeout_seconds":spec.timeout,"timeout_default":args["timeout_seconds"].is_null()});
            if let Some(binding) = &checkout { h["checkout"] = binding.clone(); }
            let handle = h.clone();
            let op = operation.clone();
            let t = i.task.clone();
            let actor = c.channel_id.clone();
            let key = args["request_key"].as_str().unwrap().to_owned();
            let committing = std::time::Instant::now();
            let mut stages = timings.clone();
            stages.insert("authorize_commit_ms".into(), json!(authorizing));
            let launch_authority = scoped.clone();
            let launch_credential = c.clone();
            let launch_mode = mode.clone();
            let launch_denied = denied.clone();
            let launch_checkout = checkout.clone();
            let launch_fence = fence.clone();
            if let Some(fence) = &fence {
                permit = crate::native_resources::command_channel(
                    &ex, &i, &argv, &placement, child.id(), wire_cancel.clone(),
                    park.as_ref().map(|p| (p.cancel.subscribe(), p.origin.clone())),
                    || fence.check(&ex, &c),
                ).await?;
            }
            if let Some(park) = &park {
                park.admitted().await?;
            }
            recv(ex.publication(move |store| {
                if let Some(binding) = &launch_checkout {
                    if !crate::native_project::retained_checkout_matches(store, &t, binding)? {
                        return Err(CoreError::Refused("worktree_binding_invalid"));
                    }
                }
                store.write(|db| {
                if let Some(fence) = launch_fence {
                    fence.check_tx(db, &launch_credential)?;
                }
                if let Some(authority) = &launch_authority {
                    let current = channels::authenticate(db, &launch_credential.channel_id, launch_credential.secret(), true)?;
                    if access::current(db, &current.task)? != launch_mode || native_commands::denials(db, &current.task)? != launch_denied {
                        return Err(CoreError::Refused("access_changed"));
                    }
                    authority.check(db, &current)?;
                }
                // A receipt the runtime already settled (its call was lost) never launches.
                let bound = db.execute("UPDATE runtime_requests SET result_json=json_set(json_remove(result_json,'$.launch_phase'),'$.handle',json(?))
                    WHERE task_id=? AND actor=? AND request_key=? AND operation=?
                    AND json_extract(result_json,'$.tool_call_ref')=?
                    AND json_extract(result_json,'$.settled') IS NOT 1",
                    (handle.to_string(),&t,&actor,&key,&op,handle["reference"].as_str()))?;
                if bound != 1 {
                    return Err(CoreError::Refused("command_outcome_unknown"));
                }
                stages.insert("bind_queued_ms".into(), json!(committing.elapsed().as_millis() as u64));
                lifecycle::event_tx(db,&t,"NATIVE_COMMAND_PROCESS",json!({
                    "ref":handle["reference"],"process_identity":handle["identity"],"supervised":true,
                    "timings":stages}))?;
                Ok(())
                })
            })?).await.inspect_err(|e| cause = Some(store_cause(e)))?;
            // The payload may run from here on: a "before" observation still running is
            // checked against this instant.
            crate::native_resources::check_wire_launch(wire_cancel.as_ref())?;
            if let Some(park) = &park {
                if *park.cancel.borrow() {
                    return Err(CoreError::Refused(requested_stop(&park.origin).code()));
                }
            }
            launch.released();
            input.write_all(supervisor::release_message(wire_cancel.as_ref()).as_bytes()).await?;
            permit.released();
            break observed_work_set;
        }
        if v["authorize"] != true {
            cause = Some("invalid_supervisor_message".into());
            return Err(CoreError::Refused("invalid_command_supervisor"));
        }
        input.write_all(b"go\n").await?;
    };
    Ok::<_, CoreError>((child, messages, h, input, observed_work_set))
    }
    .await;
    match attempt_result {
        Ok(v) => break v,
        Err(e) if attempts < LAUNCH_RETRIES && prestart_retryable(cause.as_deref()) => {
            // The payload was never released: preparing again cannot repeat an effect.
            attempts += 1;
            retried.push(cause.take().unwrap_or_default());
            tokio::time::sleep(Duration::from_millis(250 * u64::from(attempts))).await;
            let _ = e;
        }
        Err(e) => return Err(e),
    }
    };
    let authority_pipe = lease.then_some(input);
    if !retried.is_empty() {
        timings.insert("launch_retries".into(), json!(retried.len()));
    }
    Ok::<_, CoreError>((child, messages, h, authority_pipe, observed_work_set))
    }
    .await;
    let (mut child, _messages, h, authority_pipe, work_set) = match launched {
        Ok(launched) => {
            unreleased.ex = None;
            phases.insert(
                "supervisor_start_ms".into(),
                json!(launch_started.elapsed().as_millis() as u64),
            );
            launched
        }
        Err(error) => {
            // The supervisor never received the final `go` (an unwritable pipe means
            // it is gone): the payload provably never started. Settle before replying.
            unreleased.ex = None;
            let (t, a, k, r) = (
                unreleased.task.clone(),
                unreleased.actor.clone(),
                unreleased.key.clone(),
                unreleased.reference.clone(),
            );
            let cause = cause.unwrap_or_else(|| store_cause(&error));
            // A timeout, lost pipe or authority failure is not an explicit
            // launcher failure, even when we never released the payload.
            let evidence = if launcher_failure(Some(&cause)) {
                PRESTART_LAUNCHER_FAILURE
            } else {
                "payload_never_released"
            };
            let timings = Value::Object(timings);
            if let Ok(reply) = ex.write(move |db| {
                native_commands::settle_unrecorded_tx(
                    db,
                    &t,
                    &a,
                    &k,
                    Some(&r),
                    "command_not_started",
                    None,
                    evidence,
                    Some(&cause),
                    &timings,
                )
            }) {
                let _ = reply.await;
            }
            return Err(error);
        }
    };
    let guard = StopOnDrop {
        dir: dir.clone(),
        handle: h.clone(),
    };
    let unknown_task = i.task.clone();
    let (cancel, stop_origin) = park.as_ref().map_or_else(
        || {
            (
                watch::channel(false).0,
                crate::native_owner_controls::StopOrigin::default(),
            )
        },
        |park| (park.cancel.clone(), park.origin.clone()),
    );
    let mut cancelled = cancel.subscribe();
    let (done, finished) = watch::channel(false);
    running.lock().await.insert(
        reference.clone(),
        crate::native_owner_controls::RunningCommand {
            task: i.task.clone(),
            channel: c.channel_id.clone(),
            cancel,
            done: finished,
            origin: stop_origin.clone(),
        },
    );
    let status_executor = ex.clone();
    let status_credential = c.clone();
    let pending_reference = reference.clone();
    let diagnostic_channel = c.clone();
    let diagnostic_key = args["request_key"].as_str().unwrap().to_owned();
    let suggest_wait = args["allow_wait"] == true;
    let monitor = tokio::spawn(async move {
        // A running receipt can return before the payload settles.
        let _permit = permit;
        let mut authority_pipe = authority_pipe;
        let mut phase = "process_observation";
        let mut last_confirmed = std::time::Instant::now() - AUTHORITY_POLL;
        let mut stop_sent = false;
        let result = async {
            let process_started = std::time::Instant::now();
            let mut poll = Duration::from_millis(2);
            let mut status = loop {
                let status = observe(&dir, &h)?;
                if status["state"] == "finished" {
                    break status;
                }
                // Check authority at AUTHORITY_POLL, independently of process exit
                // polling and well inside the two-second lease. Stop requests take priority.
                let reason = if stop_sent {
                    None
                } else if *cancelled.borrow() {
                    Some(requested_stop(&stop_origin))
                } else if last_confirmed.elapsed() < AUTHORITY_POLL {
                    None
                } else {
                    let authorization = authorize(
                        &ex,
                        &c,
                        &mode,
                        &denied,
                        readonly,
                        &reference,
                        AuthorityPhase::Running,
                        scoped.as_ref(),
                    );
                    let result = if lease {
                        tokio::time::timeout(Duration::from_secs(1), authorization).await
                    } else {
                        Ok(authorization.await)
                    };
                    last_confirmed = std::time::Instant::now();
                    match result {
                        Err(_) => Some(StopReason::AuthorityLeaseLost),
                        Ok(Err(error)) => Some(StopReason::revoked(&error)),
                        Ok(Ok(())) => match authority_pipe.as_mut() {
                            Some(pipe) => (!matches!(
                                tokio::time::timeout(
                                    Duration::from_millis(200),
                                    pipe.write_all(&[supervisor::AUTHORITY_HEARTBEAT])
                                )
                                .await,
                                Ok(Ok(()))
                            ))
                            .then_some(StopReason::AuthorityLeaseLost),
                            None => None,
                        },
                    }
                };
                if let Some(reason) = reason {
                    // EOF is a fail-closed stop even if retaining a stop marker
                    // fails. A stuck monitor also stops renewing the lease.
                    let marker = stop(&dir, &h, reason);
                    authority_pipe.take();
                    marker?;
                    stop_sent = true;
                }
                // Back off from 2 ms: a trivial command is seen at once, a long one polls at 50 ms.
                tokio::select! { _=tokio::time::sleep(poll)=>{},
                _=cancelled.changed()=>{} }
                poll = (poll * 2).min(Duration::from_millis(50));
            };
            phase = "settlement";
            phases.insert(
                "process_wait_ms".into(),
                json!(process_started.elapsed().as_millis() as u64),
            );
            let observed = before.finish().await;
            let listing_started = std::time::Instant::now();
            let (after, mut changes) = tokio::join!(
                async {
                    if bind_review_search {
                        if status["failure"].is_null()
                            && status["exit_code"].as_i64().is_some_and(|code| code != 0)
                        {
                            crate::native_effects::observe_digest(root.clone())
                                .await
                                .ok()
                        } else {
                            None
                        }
                    } else if scoped.is_some() {
                        None
                    } else {
                        native_commands::check_digest(root.clone(), &argv).await
                    }
                },
                async {
                    match &observed.listing {
                        None => crate::native_change_set::unchanged("read_only"),
                        Some(listed) => crate::native_change_set::record_with(
                            listed,
                            &crate::native_change_set::snapshot(root.clone()).await,
                            observed.touched.as_ref(),
                        ),
                    }
                }
            );
            crate::native_change_set::add(&mut changes, &observed.meta);
            phases.insert(
                "change_listing_ms".into(),
                json!(listing_started.elapsed().as_millis() as u64),
            );
            let revision = if observed.digest == after {
                after
            } else {
                None
            };
            let work_set = if let Some((assignment, paths, start)) = work_set {
                crate::native_work_set::observe(root.clone(), paths.clone())
                    .await
                    .map(|end| (assignment, paths, start, end))
            } else {
                None
            };
            let actor = c.channel_id;
            let task = i.task;
            let key = args["request_key"].as_str().unwrap().to_owned();
            let h = h.clone();
            status["phase_ms"] = Value::Object(std::mem::take(&mut phases));
            let queued = std::time::Instant::now();
            recv(ex.publication(move |s| {
                let mut status = status;
                status["phase_ms"]["settle_queue_ms"] = json!(queued.elapsed().as_millis() as u64);
                settle_observed(
                    s,
                    &task,
                    &actor,
                    &key,
                    &h,
                    &status,
                    revision,
                    Some(changes),
                    work_set
                        .as_ref()
                        .map(|(a, p, s, e)| (a.as_str(), p.as_slice(), s.as_str(), e.as_str())),
                    true,
                )
            })?)
            .await
        }
        .await;
        drop(authority_pipe);
        // Legacy supervisors survive service death for observation. Scoped
        // ones stop without the live lease. Neither may invent a result.
        let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
        if result.is_ok() {
            done.send_replace(true);
        } else {
            if let Err(error) = &result {
                native_commands::record_failure(
                    &ex,
                    &diagnostic_channel,
                    &diagnostic_key,
                    phase,
                    error,
                )
                .await;
            }
            let h = guard.handle.clone();
            let t = unknown_task.clone();
            let _ = recv(ex.publication(move |s| unknown(s, &t, &h))?).await;
            // Settle the receipt at once when its process is provably gone (a live
            // supervisor keeps it open for the re-settle of orphaned receipts).
            let actor = diagnostic_channel.channel_id.clone();
            let key = diagnostic_key.clone();
            let _ =
                recv(ex.publication(move |s| resettle_row(s, &unknown_task, &actor, &key, false))?)
                    .await;
        }
        drop(guard);
        running.lock().await.remove(&reference);
        result.map_err(|_| CoreError::Refused("command_outcome_unknown"))
    });
    match tokio::time::timeout(Duration::from_secs(5), monitor).await {
        Ok(joined) => joined
            .map_err(|_| CoreError::Refused("command_outcome_unknown"))?
            .map(crate::native_sources::reply),
        Err(_) => {
            recv(status_executor.publication(move |store| {
                let c = status_credential;
                let identity =
                    store.read(|db| channels::authenticate(db, &c.channel_id, c.secret(), true))?;
                let mut response = status(store, &identity.task, &c.channel_id, &pending_reference)?;
                if !wire_cancel.as_ref().is_some_and(|request| request.parked())
                    && identity.assignment.is_some() && response["structuredContent"]["settled"] == false {
                    // A command can finish before the worker ends its turn. Remember
                    // which worker actually received a pending reply in this turn.
                    store.append_command_observation(
                        &identity.task,
                        CommandObservationEvent::PendingReply,
                        json!({"ref":pending_reference,"channel_id":c.channel_id,"attempt":identity.attempt}),
                    )?;
                    if suggest_wait && operation == "command_run" {
                        native_commands::suggest_wait(&mut response["structuredContent"], &pending_reference)?;
                        response["content"][0]["text"] = json!(response["structuredContent"].to_string());
                    }
                }
                Ok(response)
            })?)
            .await
        }
    }
}
pub(super) fn public_status(store: &Store, task: &str, record: &Value) -> CoreResult<Value> {
    public_status_with_recovery(store, task, record, |reference| {
        store.command_recovered_unknown(task, reference)
    })
}

fn public_status_with_recovery(
    store: &Store,
    task: &str,
    record: &Value,
    recovered: impl FnOnce(&str) -> CoreResult<bool>,
) -> CoreResult<Value> {
    if record["settled"] == true {
        let mut value = record.clone();
        value
            .as_object_mut()
            .ok_or(CoreError::Refused("invalid_command_handle"))?
            .remove("handle");
        return Ok(value);
    }
    let h = &record["handle"];
    if !h.is_object() && record["launch_phase"] == "queued" {
        // Parked while queued for launch admission: it runs once admitted.
        return Ok(
            json!({"state":"queued","tool_call_ref":record["tool_call_ref"],
            "complete":false,"settled":false,"launched":false,"queued_for":"launch_admission"}),
        );
    }
    let Some(reference) = h["reference"]
        .as_str()
        .filter(|reference| h.is_object() && record["tool_call_ref"] == *reference)
    else {
        return Err(CoreError::Refused("command_outcome_unknown"));
    };
    if recovered(reference)? {
        return Err(CoreError::Refused("command_outcome_unknown"));
    }
    let status = observe(&directory(store, task), h)
        .map_err(|_| CoreError::Refused("command_outcome_unknown"))?;
    Ok(
        json!({"state":if status["state"]=="finished" {"settling"} else {"running"},
        "tool_call_ref":h["reference"],"complete":false,"settled":false}),
    )
}

pub(super) fn status(
    store: &Store,
    task: &str,
    channel: &str,
    reference: &str,
) -> CoreResult<Value> {
    let (row, recovery) = store
        .read_command_status(task, channel, reference)?
        .filter(|(row, _)| {
            row.operation != "outside_command"
                || row.record["settled"] == true
                || row.record["wait_supported"] == true
        })
        .ok_or(CoreError::Refused("unknown_command_ref"))?;
    let receipt = row.record;
    if receipt["settled"] == true && receipt["reply"].is_object() {
        // Synchronous host calls have a terminal reply too. Read that exact
        // outcome without granting wait admission or relaunching the command.
        return Ok(receipt["reply"].clone());
    }
    if receipt["wait_supported"] == true && receipt["settled"] != true {
        if let Some(unknown) = recovery {
            return Ok(crate::native_sources::reply(unknown));
        }
        // The host monitor owns the process; a PID or an absent in-memory entry
        // is never proof of a successful command. Recovery settles the same row.
        return Ok(crate::native_sources::reply(
            json!({"state":"running","tool_call_ref":reference,
            "complete":false,"settled":false,"wait_supported":true}),
        ));
    }
    public_status_with_recovery(store, task, &receipt, |_| Ok(recovery.is_some()))
        .map(crate::native_sources::reply)
}

pub(super) async fn recover(runtime: &crate::native_runtime::Runtime) -> CoreResult<()> {
    let ex = runtime.host.executor.clone();
    let running = runtime.host.commands.clone();
    let rows = recv(ex.publication(Store::pending_command_handles)?).await?;
    for (task, actor, key, raw) in rows {
        let intent: Value = serde_json::from_str(&raw)?;
        let h = intent["handle"].clone();
        let reference = h["reference"]
            .as_str()
            .ok_or(CoreError::Refused("invalid_command_handle"))?
            .to_owned();
        if running.lock().await.contains_key(&reference) {
            continue;
        }
        let t = task.clone();
        let handle = h.clone();
        let attached = recv(ex.publication(move |s| {
            let status = match observe(&directory(s, &t), &handle) {
                Ok(v) => v,
                Err(_) => {
                    unknown(s, &t, &handle)?;
                    return Ok(false);
                }
            };
            Ok(status["state"] == "finished" || status["state"] == "ready")
        })?)
        .await?;
        if !attached {
            continue;
        }
        let (cancel, mut cancelled) = watch::channel(false);
        let (done, finished) = watch::channel(false);
        let stop_origin = crate::native_owner_controls::StopOrigin::default();
        running.lock().await.insert(
            reference.clone(),
            crate::native_owner_controls::RunningCommand {
                task: task.clone(),
                channel: actor.clone(),
                cancel,
                done: finished,
                origin: stop_origin.clone(),
            },
        );
        let ex = ex.clone();
        let running = running.clone();
        let shutdown = runtime.stop.subscribe();
        runtime.spawn_recovery(async move {
            let mut confirmed=false;
            let mut recorded: Option<Option<Value>> = None;
            let policy = Arc::new(std::sync::Mutex::new(cortex_core::store::CommandPolicyWatch::default()));
            loop {
                let t=task.clone();let handle=h.clone();let a=actor.clone();let k=key.clone();
                let requested = if *cancelled.borrow() {
                    Some(requested_stop(&stop_origin))
                } else {
                    (*shutdown.borrow()).then_some(StopReason::RuntimeStopped)
                };
                // A finished command's change record comes from the "before" listing
                // persisted at its start; listing the checkout now is asynchronous.
                if recorded.is_none() {
                    let (t2,h2)=(task.clone(),h.clone());
                    let finished_dir=match ex.publication(move|s|{
                        let dir=directory(s,&t2);
                        Ok(matches!(observe(&dir,&h2),Ok(st) if st["state"]=="finished").then_some(dir))
                    }) {Ok(r)=>recv(r).await,Err(e)=>Err(e)};
                    if let Ok(Some(dir))=finished_dir {
                        recorded=Some(recovered_changes(&dir,&h).await);
                    }
                }
                let changes=recorded.clone().flatten();
                let policy = policy.clone();
                let receiver=ex.publication(move|s|{
                    let dir=directory(s,&t);
                    match observe(&dir,&handle) {
                        Ok(status) if status["state"]=="finished" => {
                            let confirmed=settle(s,&t,&a,&k,&handle,&status,None,changes,None).is_ok();
                            if !confirmed {unknown(s,&t,&handle)?;}
                            Ok(Some(confirmed))
                        },
                        Ok(_) => {
                            let (state,mode,denied,coordinator_stopped) = policy.lock()
                                .map_err(|_|CoreError::Refused("storage_unavailable"))?.read(s,&t,&a)?;
                            for path in &denied { crate::native_project::safe(path)?; }
                            let policy_changed=mode!=handle["mode"].as_str().unwrap_or("")
                                || json!(denied)!=handle["denied"];
                            let reason = requested.or_else(|| {
                                if coordinator_stopped || matches!(state.as_str(),"PAUSED"|"CANCELLED"|"FAILED"|"COMPLETED") {
                                    Some(StopReason::RuntimeStopped)
                                } else {
                                    policy_changed.then_some(StopReason::ExecutionPolicyChanged)
                                }
                            });
                            if let Some(reason) = reason {
                                stop(&dir,&handle,reason)?;
                            }
                            Ok(None)
                        },
                        Err(_) => {unknown(s,&t,&handle)?;Ok(Some(false))},
                    }
                });
                let Ok(receiver)=receiver else {break};
                let step=recv(receiver).await;
                match step {Ok(Some(value))=>{confirmed=value;break},Ok(None)=>{},Err(_)=>break}
                tokio::select!{_=tokio::time::sleep(Duration::from_millis(50))=>{},_=cancelled.changed()=>{}}
            }
            if confirmed {done.send_replace(true);}
            running.lock().await.remove(&reference);
        }).await;
    }
    Ok(())
}

/// A monitor that failed after its payload was released no longer watches it. The
/// process must not outlive that loss: stop it through its handle, wait a bounded
/// time for the supervisor's terminal status, and settle the receipt from that
/// status (without a change record). Returns whether the receipt is settled now;
/// anything else is left to the live re-settlement of orphaned receipts.
pub(super) async fn conclude_after_monitor_loss(
    ex: &Arc<StoreExecutor>,
    task: &str,
    actor: &str,
    key: &str,
) -> CoreResult<bool> {
    let (t, a, k) = (task.to_owned(), actor.to_owned(), key.to_owned());
    let Some(handle) = recv(ex.read_store(move |store| {
        let Some((operation, raw)) = store.command_by_request(&t, &a, &k)? else {
            return Ok(None);
        };
        if operation != "outside_command" {
            return Ok(None);
        }
        let receipt: Value = serde_json::from_str(&raw)?;
        Ok(
            (receipt["settled"] != true && receipt["handle"].is_object())
                .then(|| receipt["handle"].clone()),
        )
    })?)
    .await?
    else {
        return Ok(false);
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut stopped = false;
    loop {
        let (t, a, k, h) = (
            task.to_owned(),
            actor.to_owned(),
            key.to_owned(),
            handle.clone(),
        );
        let write_stop = !stopped;
        let step = recv(ex.publication(move |s| {
            let dir = directory(s, &t);
            let status = observe(&dir, &h)?;
            if status["state"] == "finished" {
                settle(s, &t, &a, &k, &h, &status, None, None, None)?;
                return Ok(true);
            }
            if write_stop {
                stop(&dir, &h, StopReason::RuntimeStopped)?;
            }
            Ok(false)
        })?)
        .await;
        match step {
            Ok(true) => return Ok(true),
            Ok(false) => stopped = true,
            Err(_) => return Ok(false),
        }
        if std::time::Instant::now() >= deadline {
            return Ok(false);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// What one check of an orphaned command receipt did.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Resettled {
    /// The receipt is settled now (with its recorded outcome, or as not started/unknown).
    Settled,
    /// Its process may still run, its absence cannot be proven, or its call may still act.
    Left,
}

fn boot_id() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()
        .map(|b| b.trim().to_owned())
        .filter(|b| !b.is_empty())
}

/// Whether the actor channel could still authenticate: the rows
/// `channels::authenticate` requires, without its secret. A call whose channel
/// cannot authenticate can neither launch nor settle its own receipt any more.
fn channel_may_act(db: &rusqlite::Connection, channel: &str) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM trusted_channels c JOIN task_owners o ON o.task_id=c.task_id AND o.epoch=c.owner_epoch
        JOIN runtime_tasks t ON t.task_id=c.task_id
        JOIN delegation_provisioning p ON p.task_id=c.task_id AND p.channel_id=c.channel_id
            AND p.attempt_id=c.attempt_id AND p.owner_epoch=c.owner_epoch
        LEFT JOIN runtime_nodes n ON n.task_id=c.task_id AND n.assignment_ref=p.idempotency_key
        WHERE c.channel_id=? AND c.revoked_at IS NULL AND (c.expires_at IS NULL OR c.expires_at>?)
        AND NOT EXISTS(SELECT 1 FROM task_stopped WHERE task_id=c.task_id)
        AND (c.role='coordinator' AND p.role_id='orchestrator' OR
            c.role='worker' AND n.status='running' AND n.result_json IS NULL AND n.revision=t.revision
            AND c.assignment_id=n.assignment_ref AND p.role_id=n.role))",
        (channel, cortex_core::now()),
        |r| r.get(0),
    )?)
}

/// An unsettled command remains the runtime's responsibility unless recovery
/// identifies the exact legacy outside command and there is no producer or
/// process record that could still supply its outcome.
pub(crate) fn unsettled_commands(
    db: &rusqlite::Connection,
    task: &str,
) -> CoreResult<(bool, bool)> {
    let mut statement = db.prepare(
        "SELECT r.actor, json_extract(r.result_json,'$.tool_call_ref'),
          r.operation='outside_command' AND json_type(r.result_json,'$.handle') IS NOT 'object'
          AND EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=r.task_id
            AND e.type='NATIVE_COMMAND_RECOVERED'
            AND json_extract(e.payload_json,'$.request_key')=r.request_key
            AND json_extract(e.payload_json,'$.channel_id')=r.actor
            AND json_extract(e.payload_json,'$.ref')=json_extract(r.result_json,'$.tool_call_ref')
            AND json_extract(e.payload_json,'$.handle_state')='unknown'
            AND json_extract(e.payload_json,'$.leader_observation')='identity_unavailable'
            AND json_type(e.payload_json,'$.process_identity')='null')
          AND NOT EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=r.task_id
            AND ((e.type='NATIVE_COMMAND_PROCESS'
                  AND json_extract(e.payload_json,'$.ref')=json_extract(r.result_json,'$.tool_call_ref'))
              OR (e.type='NATIVE_COMMAND_FINISHED'
                  AND json_extract(e.payload_json,'$.receipt.tool_call_ref')=json_extract(r.result_json,'$.tool_call_ref'))))
         FROM runtime_requests r WHERE r.task_id=? AND r.operation IN ('outside_command','command_run')
         AND json_extract(r.result_json,'$.complete') IS NOT 1
         AND json_extract(r.result_json,'$.status') IS NOT 'complete'
         AND json_extract(r.result_json,'$.settled') IS NOT 1",
    )?;
    let mut rows = statement.query([task])?;
    let mut unobservable = false;
    while let Some(row) = rows.next()? {
        let actor: String = row.get(0)?;
        let reference: Option<String> = row.get(1)?;
        let recovered: bool = row.get(2)?;
        if !recovered
            || reference.as_deref().is_none_or(native_commands::in_flight)
            || channel_may_act(db, &actor)?
        {
            return Ok((true, unobservable));
        }
        unobservable = true;
    }
    Ok((false, unobservable))
}

/// The recorded process identity (`NATIVE_COMMAND_PROCESS`) of an unsupervised
/// launch: the direct child, which leads its own process group.
fn committed_process_record(
    store: &Store,
    task: &str,
    reference: &str,
) -> CoreResult<Option<Value>> {
    match store.file_command_process(task, reference)? {
        Some(identity) => Ok(identity),
        None => store.read(|db| process_record(db, task, reference)),
    }
}

fn process_record(
    db: &rusqlite::Connection,
    task: &str,
    reference: &str,
) -> CoreResult<Option<Value>> {
    use rusqlite::OptionalExtension;
    let raw: Option<String> = db.query_row("SELECT payload_json FROM runtime_events WHERE task_id=? AND type='NATIVE_COMMAND_PROCESS'
        AND json_extract(payload_json,'$.ref')=? ORDER BY id DESC LIMIT 1", (task, reference), |r| r.get(0)).optional()?;
    Ok(raw
        .and_then(|p| serde_json::from_str::<Value>(&p).ok())
        .map(|p| p["process_identity"].clone())
        .filter(Value::is_object))
}

/// An unsupervised process is gone when it ran in an earlier boot, or when neither
/// its exact process (pid with the recorded start time) nor any member of its
/// process group exists: the group is the boundary the runtime itself stops.
fn inline_gone(identity: &Value, boot: Option<&str>) -> Option<&'static str> {
    if boot.is_some()
        && identity["boot_id"]
            .as_str()
            .is_some_and(|b| Some(b) != boot)
    {
        return Some("previous_boot");
    }
    let pid = identity["pid"].as_i64()?;
    let start = identity["start_ticks"].as_u64()?.to_string();
    (!crate::native_recovery::recorded_process_alive(pid, pid, &start))
        .then_some("process_group_gone")
}

/// Settles one unsettled `command_run`/`outside_command` receipt only on proof
/// that nothing can still run it; it never signals, stops or relaunches anything
/// and never records a success it did not observe:
/// - a supervisor whose status is `finished` settles the receipt with its recorded
///   outcome, or (output unverifiable) as `outcome_not_recorded` with its exit code;
/// - a supervised launch whose supervisor is gone is settled `outcome_not_recorded`
///   when it ran in an earlier boot, when the payload's recorded process group has
///   no member; otherwise it stays unknown (no profile runs in its own PID
///   namespace, so a lost supervisor alone proves nothing);
/// - a `command_run` receipt without a bound supervisor never launched (the payload
///   is released only after the handle commits): `command_not_started`;
/// - an unsupervised process (outside commands, legacy launches) is gone per
///   [`inline_gone`], or its finish event already recorded the exit;
/// - an outside command receipt changes only once its channel can no longer act
///   (or at startup, when no call of an earlier service can still run); one
///   without a command reference never launched.
pub(super) fn resettle_row(
    store: &Store,
    task: &str,
    actor: &str,
    key: &str,
    startup: bool,
) -> CoreResult<Resettled> {
    resettle_row_with_boot(
        store,
        task,
        actor,
        key,
        startup,
        legacy_command_boot::known_local_boot,
    )
}

pub(super) fn resettle_row_with_boot(
    store: &Store,
    task: &str,
    actor: &str,
    key: &str,
    startup: bool,
    known_local_boot: impl Fn(&str) -> bool,
) -> CoreResult<Resettled> {
    let row = store.command_by_request(task, actor, key)?;
    let Some((operation, raw)) = row else {
        return Ok(Resettled::Left);
    };
    let v: Value = serde_json::from_str(&raw)?;
    if v["settled"] == true || v["complete"] == true {
        return Ok(Resettled::Left);
    }
    let reference = v["tool_call_ref"].as_str().map(str::to_owned);
    let boot = boot_id();
    let mut legacy_boot = None;
    let decision: Option<(&str, Option<i64>, &str)> =
        if matches!(operation.as_str(), "command_run" | "project_git")
            || operation == "outside_command" && v["handle"].is_object()
        {
            let h = &v["handle"];
            if h.is_object() {
                if h["reference"].as_str() != reference.as_deref() {
                    return Ok(Resettled::Left);
                }
                let status = bound_status(&directory(store, task), h).ok();
                if let Some(status) = status.as_ref().filter(|s| s["state"] == "finished") {
                    if settle(store, task, actor, key, h, status, None, None, None).is_ok() {
                        return Ok(Resettled::Settled);
                    }
                    Some((
                        "outcome_not_recorded",
                        status["exit_code"].as_i64(),
                        "supervisor_finished",
                    ))
                } else {
                    let identity = &h["identity"];
                    let pid = identity["pid"].as_u64().and_then(|p| u32::try_from(p).ok());
                    if boot.is_some()
                        && identity["boot_id"]
                            .as_str()
                            .is_some_and(|b| Some(b) != boot.as_deref())
                    {
                        Some(("outcome_not_recorded", None, "previous_boot"))
                    } else if pid.is_none()
                        || supervisor::identity(pid.unwrap()).as_ref() == Some(identity)
                    {
                        None
                    } else if let Some(group) = status.as_ref().and_then(|s| s["group"].as_i64()) {
                        let start = status
                            .as_ref()
                            .and_then(|s| s["payload"]["start_ticks"].as_u64())
                            .map(|start| start.to_string())
                            .unwrap_or_default();
                        (!crate::native_recovery::recorded_process_alive(group, group, &start))
                            .then_some((
                                "outcome_not_recorded",
                                None,
                                "supervisor_and_process_group_gone",
                            ))
                    } else if operation == "outside_command"
                        && v["launch_protocol"] == native_commands::OUTSIDE_LAUNCH_PROTOCOL
                        && status
                            .as_ref()
                            .is_some_and(|s| s["state"] == "ready" && s["group"].is_null())
                        && pid.is_some_and(|pid| {
                            identity["start_ticks"].as_u64().is_some_and(|start| {
                                !crate::native_recovery::recorded_process_alive(
                                    pid.into(),
                                    pid.into(),
                                    &start.to_string(),
                                )
                            })
                        })
                    {
                        // This protocol never authorizes exec until READY names
                        // the payload group. The lost supervisor never reached it.
                        Some(("command_not_started", None, "payload_never_released"))
                    } else {
                        None
                    }
                }
            } else if let Some(reference) = reference.as_deref() {
                match committed_process_record(store, task, reference)? {
                    Some(identity) => match inline_gone(&identity, boot.as_deref()) {
                        Some(e) => Some(("outcome_not_recorded", None, e)),
                        None => None,
                    },
                    None => Some(("command_not_started", None, "no_supervisor_bound")),
                }
            } else {
                None
            }
        } else {
            match reference.as_deref() {
                None => Some(("command_not_started", None, "not_launched")),
                Some(_)
                    if v["launch_protocol"] == native_commands::OUTSIDE_LAUNCH_PROTOCOL
                        && v["launch_phase"] == "preparing" =>
                {
                    Some(("command_not_started", None, "payload_never_released"))
                }
                Some(reference) => {
                    let exit = match store.file_recorded_exit(task, actor, key, reference)? {
                        FileRecordedExit::Legacy => store.read(|db| {
                            native_commands::recorded_exit_tx(db, task, actor, key, reference)
                        })?,
                        FileRecordedExit::Missing => None,
                        FileRecordedExit::Finished(code) => Some(code),
                    };
                    match exit {
                        Some(code) => Some(("outcome_not_recorded", code, "finished_receipt")),
                        None => match committed_process_record(store, task, reference)? {
                            Some(identity) => inline_gone(&identity, boot.as_deref())
                                .map(|e| ("outcome_not_recorded", None, e)),
                            None if v["handle"].is_null()
                                && v["wait_supported"] == false
                                && !native_commands::in_flight(reference) =>
                            {
                                if let Some(current) = boot.as_deref() {
                                    legacy_boot = store
                                        .read(|db| {
                                            legacy_command_boot::previous_bridge_boot(
                                                db, task, actor, key, reference, current,
                                            )
                                        })?
                                        .filter(|candidate| known_local_boot(candidate));
                                }
                                legacy_boot.as_ref().map(|_| {
                                    ("outcome_not_recorded", None, "previous_boot_same_bridge")
                                })
                            }
                            None => None,
                        },
                    }
                }
            }
        };
    let Some((failure, code, evidence)) = decision else {
        return Ok(Resettled::Left);
    };
    let outside = operation == "outside_command";
    let changed = store.write(|db| {
        // A queued launch can acquire a handle without changing its reference.
        // Apply the observation only to the exact receipt that was inspected.
        if !db.query_row("SELECT EXISTS(SELECT 1 FROM runtime_requests WHERE task_id=?
            AND actor=? AND request_key=? AND operation=? AND result_json=?)",
            (task, actor, key, &operation, &raw), |row| row.get::<_, bool>(0))?
        {
            return Ok(false);
        }
        if let Some(previous) = &legacy_boot {
            let (Some(reference), Some(current)) = (reference.as_deref(), boot.as_deref()) else {
                return Ok(false);
            };
            if native_commands::in_flight(reference)
                || process_record(db, task, reference)?.is_some()
                || legacy_command_boot::previous_bridge_boot(db, task, actor, key, reference, current)?.as_ref() != Some(previous)
            {
                return Ok(false);
            }
        }
        let never_released = outside && v["launch_protocol"] == native_commands::OUTSIDE_LAUNCH_PROTOCOL
            && v["launch_phase"] == "preparing" && v["handle"].is_null()
            && reference.as_deref().is_none_or(|reference| !native_commands::in_flight(reference));
        if outside && v["launch_protocol"] == native_commands::OUTSIDE_LAUNCH_PROTOCOL
            && v["launch_phase"] == "preparing"
            && !never_released
        {
            return Ok(false);
        }
        if outside && !startup && !never_released && channel_may_act(db, actor)? {
            return Ok(false);
        }
        let changed = native_commands::settle_unrecorded_tx(
            db,
            task,
            actor,
            key,
            reference.as_deref(),
            failure,
            code,
            evidence,
            None,
            &Value::Null,
        )?;
        if changed {
            if let Some(previous) = &legacy_boot {
                lifecycle::event_tx(db, task, "NATIVE_COMMAND_PREVIOUS_BOOT_CONFIRMED",
                    json!({"channel_id":actor,"request_key":key,"ref":reference,
                        "previous_boot":previous,"current_boot":boot,"outcome":"unknown","replayed":false}))?;
            }
        }
        Ok(changed)
    })?;
    Ok(if changed {
        Resettled::Settled
    } else {
        Resettled::Left
    })
}

/// Preserve the live observer's opportunity to bind checkout evidence.
pub(super) fn import_unobserved(
    store: &Store,
    task: &str,
    actor: &str,
    reference: &str,
    monitor_active: bool,
) -> CoreResult<()> {
    if monitor_active || native_commands::in_flight(reference) {
        return Ok(());
    }
    import_finished(store, task, actor, reference)
}

/// Recover a finished supervisor's receipt before a wait resumes without its monitor.
/// The channel and reference come from the retained wait, and an ambiguous row
/// cannot supply evidence for that wait.
pub(super) fn import_finished(
    store: &Store,
    task: &str,
    actor: &str,
    reference: &str,
) -> CoreResult<()> {
    let Some(row) = store
        .read_command_receipt(task, actor, reference)?
        .filter(|row| row.operation != "project_git")
    else {
        return Ok(());
    };
    let key = row.request_key;
    let receipt = row.record;
    let handle = &receipt["handle"];
    if receipt["settled"] == true || handle["reference"] != reference {
        return Ok(());
    }
    if let Ok(status) = bound_status(&directory(store, task), handle) {
        if status["state"] == "finished" {
            settle(store, task, actor, &key, handle, &status, None, None, None)?;
        }
    }
    Ok(())
}

/// A supervisor that reported `finished` this long ago has delivered everything its
/// observer needs; an observer that has still not settled the receipt is hung.
const HUNG_AFTER_FINISHED: Duration = Duration::from_secs(120);
/// Whether this receipt's supervisor finished more than [`HUNG_AFTER_FINISHED`] ago
/// while the receipt is still unsettled (the watchdog case: the observing call is
/// stuck, so nothing else would ever settle it).
fn hung_after_finish(store: &Store, task: &str, actor: &str, key: &str) -> bool {
    let Ok(Some((_, raw))) = store.command_by_request(task, actor, key) else {
        return false;
    };
    let Ok(v) = serde_json::from_str::<Value>(&raw) else {
        return false;
    };
    if v["settled"] == true || !v["handle"].is_object() {
        return false;
    }
    let Ok(file) = leaf(&v["handle"], "status") else {
        return false;
    };
    let path = directory(store, task).join(file);
    bound_status(&directory(store, task), &v["handle"]).is_ok_and(|s| s["state"] == "finished")
        && std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age >= HUNG_AFTER_FINISHED)
}

/// Checks every orphaned receipt with [`resettle_row`], skipping commands this
/// process still runs or observes (`busy` and in-flight calls). Each receipt is
/// decided alone. Returns how many were settled and the rows left open.
pub(super) fn eligible_for_resettle(
    store: &Store,
    busy: &std::collections::BTreeSet<String>,
    task: &str,
    actor: &str,
    key: &str,
    reference: Option<&str>,
) -> bool {
    !reference.is_some_and(|r| busy.contains(r) || native_commands::in_flight(r))
        || hung_after_finish(store, task, actor, key)
}

pub(super) fn resettle(
    store: &Store,
    busy: &std::collections::BTreeSet<String>,
    startup: bool,
) -> CoreResult<(usize, Vec<String>)> {
    let mut settled = 0;
    let mut left = Vec::new();
    for (task, actor, key, reference) in store.orphan_commands()? {
        if !eligible_for_resettle(store, busy, &task, &actor, &key, reference.as_deref()) {
            continue;
        }
        match resettle_row(store, &task, &actor, &key, startup) {
            Ok(Resettled::Settled) => settled += 1,
            Ok(Resettled::Left) | Err(_) => left.push(format!("{task}\u{0}{actor}\u{0}{key}")),
        }
    }
    Ok((settled, left))
}

#[cfg(test)]
mod resettle_tests {
    use super::*;
    use cortex_core::{lifecycle::TaskMachine, OpenMode, ProjectKey, StoreChannel};
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    #[test]
    fn stop_markers_bind_first_reason_to_launch_across_recovery() {
        let root = std::env::temp_dir().join(crate::native_effects::identity().unwrap());
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        let key = ProjectKey::new(&root, StoreChannel::Dev).unwrap();
        let store = Store::open(key.clone(), OpenMode::Initialize).unwrap();
        TaskMachine::new(&store)
            .create("t", "stops", "owner")
            .unwrap();
        let dir = directory(&store, "t");
        cortex_core::store::locks::private_directory(&store.key().directory().join("t"), true)
            .unwrap();
        cortex_core::store::locks::private_directory(&dir, true).unwrap();
        let identity = supervisor::identity(std::process::id()).unwrap();
        let cases = [
            ("owner", StopReason::OwnerStopped),
            ("runtime", StopReason::RuntimeStopped),
            ("revoked", StopReason::AuthorityChanged),
            ("policy", StopReason::ExecutionPolicyChanged),
            ("lease", StopReason::AuthorityLeaseLost),
            ("legacy", StopReason::StopOriginUnknown),
            ("corrupt", StopReason::StopOriginUnknown),
            ("missing", StopReason::StopOriginUnknown),
        ];
        for (case, expected) in cases {
            let reference = format!("native-command:{case}");
            let handle = json!({"reference":reference,"identity":identity,
                "status":format!("{case}.status"),"stop":format!("{case}.stop"),
                "output":format!("{case}.bin"),"id":format!("lo_{case}"),"argv":["true"],
                "cwd":"/","profile":"development","mode":"development","denied":[]});
            let path = dir.join(format!("{case}.stop"));
            match case {
                "legacy" | "corrupt" => {
                    use std::io::Write;
                    let mut f = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .mode(0o600)
                        .open(&path)
                        .unwrap();
                    if case == "corrupt" {
                        f.write_all(br#"{"reason":"owner_stopped""#).unwrap();
                    }
                }
                "missing" => {}
                _ => {
                    stop(&dir, &handle, expected).unwrap();
                    stop(
                        &dir,
                        &handle,
                        if case == "owner" {
                            StopReason::RuntimeStopped
                        } else {
                            StopReason::OwnerStopped
                        },
                    )
                    .unwrap();
                    assert_eq!(
                        supervisor::stop_reason(&path, "other", &identity),
                        Some(StopReason::StopOriginUnknown)
                    );
                    assert_eq!(
                        supervisor::stop_reason(&path, &reference, &json!({"pid":0})),
                        Some(StopReason::StopOriginUnknown)
                    );
                }
            }
            let reason = supervisor::stop_reason(&path, &reference, &identity);
            assert_eq!(reason, (case != "missing").then_some(expected));
            // Legacy supervisors wrote the same label for every marker.
            let failure = if expected == StopReason::StopOriginUnknown {
                "owner_stopped"
            } else {
                reason.unwrap().code()
            };
            supervisor::publish(
                &dir.join(format!("{case}.status")),
                &json!({
                    "ref":reference,"supervisor":identity,"state":"finished","exit_code":null,
                    "signal":9,"failure":failure,"byte_count":0,
                    "hash":"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
                }),
            )
            .unwrap();
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(dir.join(format!("{case}.bin")))
                .unwrap();
            store
                .write(|db| {
                    row(
                        db,
                        "command_run",
                        case,
                        json!({"complete":false,"tool_call_ref":reference,"handle":handle}),
                    )
                })
                .unwrap();
        }
        drop(store);
        let store = Store::open(key, OpenMode::Initialize).unwrap();
        assert_eq!(
            resettle(&store, &Default::default(), true).unwrap(),
            (cases.len(), vec![])
        );
        for (case, expected) in cases {
            let result = receipt(&store, case);
            assert_eq!(result["failure"], expected.code(), "{case}");
            assert_eq!(result["settled"], true);
            assert_eq!(result["complete"], false);
        }
        assert_eq!(
            resettle(&store, &Default::default(), true).unwrap(),
            (0, vec![])
        );
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn synchronous_outside_status_returns_the_owned_terminal_reply_without_wait_authority() {
        let root = std::env::temp_dir().join(format!(
            "command-sync-status-{}",
            crate::native_effects::identity().unwrap()
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        let store = Store::open(
            ProjectKey::new(&root, StoreChannel::Dev).unwrap(),
            OpenMode::Initialize,
        )
        .unwrap();
        TaskMachine::new(&store)
            .create("t", "command status", "owner")
            .unwrap();
        for (reference, complete, exit) in [
            ("sync-success", true, json!(0)),
            ("sync-failure", true, json!(7)),
            ("sync-unknown", false, Value::Null),
        ] {
            let reply = crate::native_sources::reply(json!({
                "tool_call_ref":reference,"complete":complete,"settled":true,
                "wait_supported":false,"exit_code":exit,"output":"retained output"
            }));
            store
                .write(|db| {
                    row(
                        db,
                        "outside_command",
                        reference,
                        json!({
                            "tool_call_ref":reference,"complete":complete,"settled":true,
                            "wait_supported":false,"reply":reply
                        }),
                    )
                })
                .unwrap();
            assert_eq!(
                status(&store, "t", "gone-channel", reference).unwrap(),
                reply
            );
            for (task, channel, reference) in [
                ("other-task", "gone-channel", reference),
                ("t", "other-channel", reference),
                ("t", "gone-channel", "missing-ref"),
            ] {
                assert!(matches!(
                    status(&store, task, channel, reference),
                    Err(CoreError::Refused("unknown_command_ref"))
                ));
            }
        }
        store
            .write(|db| {
                row(
                    db,
                    "outside_command",
                    "sync-running",
                    json!({
                        "tool_call_ref":"sync-running","settled":false,"wait_supported":false
                    }),
                )?;
                row(
                    db,
                    "outside_command",
                    "wait-running",
                    json!({
                        "tool_call_ref":"wait-running","settled":false,"wait_supported":true
                    }),
                )
            })
            .unwrap();
        assert!(matches!(
            status(&store, "t", "gone-channel", "sync-running"),
            Err(CoreError::Refused("unknown_command_ref"))
        ));
        let pending = status(&store, "t", "gone-channel", "wait-running").unwrap();
        assert_eq!(pending["structuredContent"]["settled"], false);
        assert_eq!(pending["structuredContent"]["wait_supported"], true);
        unknown(&store, "t", &json!({"reference":"wait-running"})).unwrap();
        let lost = status(&store, "t", "gone-channel", "wait-running").unwrap();
        let lost = &lost["structuredContent"];
        assert_eq!(lost["state"], "unknown");
        assert_eq!(lost["failure"], "command_outcome_unknown");
        assert_eq!(lost["settled"], false);
        assert_eq!(lost["complete"], false);
        assert!(matches!(
            status(&store, "t", "other-channel", "wait-running"),
            Err(CoreError::Refused("unknown_command_ref"))
        ));
        // A terminal receipt takes precedence over an earlier lost monitor.
        store
            .write(|db| {
                db.execute(
                    "UPDATE runtime_requests SET result_json=? WHERE request_key='wait-running'",
                    [
                        json!({"tool_call_ref":"wait-running","settled":true,"complete":true,
                    "wait_supported":true,"exit_code":7})
                        .to_string(),
                    ],
                )?;
                Ok(())
            })
            .unwrap();
        let exited = status(&store, "t", "gone-channel", "wait-running").unwrap();
        assert_eq!(exited["structuredContent"]["exit_code"], 7);
        assert_eq!(exited["structuredContent"]["settled"], true);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_lost_outside_supervisor_distinguishes_unreleased_from_unknown_exit() {
        let root = std::env::temp_dir().join(format!(
            "command-resettle-host-{}",
            crate::native_effects::identity().unwrap()
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        let store = Store::open(
            ProjectKey::new(&root, StoreChannel::Dev).unwrap(),
            OpenMode::Initialize,
        )
        .unwrap();
        TaskMachine::new(&store)
            .create("t", "recover outside supervisor", "owner")
            .unwrap();
        let dir = directory(&store, "t");
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .unwrap();
        let mut observer = Command::new("/bin/sleep")
            .arg("120")
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut payload = Command::new("/bin/sleep")
            .arg("120")
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let observer_identity = supervisor::identity(observer.id().unwrap()).unwrap();
        let payload_identity = supervisor::identity(payload.id().unwrap()).unwrap();
        for (id, released) in [("before", false), ("after", true)] {
            let filename = format!("{id}.status");
            let handle = json!({"reference":id,"identity":observer_identity,"status":filename});
            let mut observed = json!({"ref":id,"supervisor":observer_identity,"state":"ready"});
            if released {
                observed["group"] = payload_identity["pid"].clone();
                observed["payload"] = payload_identity.clone();
            }
            supervisor::publish(&dir.join(&filename), &observed).unwrap();
            store.write(|db| {
                db.execute("INSERT INTO runtime_requests VALUES ('t',?,'actor','outside_command','fixture',?)",
                    (id, json!({"tool_call_ref":id,"complete":false,"launch_phase":"registered",
                        "launch_protocol":native_commands::OUTSIDE_LAUNCH_PROTOCOL,"handle":handle}).to_string()))?;
                Ok(())
            }).unwrap();
        }
        assert!(matches!(
            resettle_row(&store, "t", "actor", "before", true).unwrap(),
            Resettled::Left
        ));
        observer.kill().await.unwrap();
        assert!(matches!(
            resettle_row(&store, "t", "actor", "before", true).unwrap(),
            Resettled::Settled
        ));
        assert!(matches!(
            resettle_row(&store, "t", "actor", "after", true).unwrap(),
            Resettled::Left
        ));
        payload.kill().await.unwrap();
        assert!(matches!(
            resettle_row(&store, "t", "actor", "after", true).unwrap(),
            Resettled::Settled
        ));
        store
            .read(|db| {
                for (id, failure, outcome) in [
                    ("before", "command_not_started", "not_started"),
                    ("after", "outcome_not_recorded", "unknown"),
                ] {
                    let raw: String = db.query_row(
                        "SELECT result_json FROM runtime_requests WHERE request_key=?",
                        [id],
                        |r| r.get(0),
                    )?;
                    let receipt: Value = serde_json::from_str(&raw)?;
                    assert_eq!(receipt["failure"], failure);
                    assert_eq!(receipt["outcome"], outcome);
                    assert_eq!(receipt["complete"], false);
                    assert_eq!(receipt["settled"], true);
                    assert!(receipt["exit_code"].is_null());
                }
                Ok(())
            })
            .unwrap();
        drop(store);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn legacy_outside_settles_only_with_exact_retired_bridge_and_local_previous_boot() {
        let root = std::env::temp_dir().join(format!(
            "command-resettle-legacy-{}",
            crate::native_effects::identity().unwrap()
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        let store = Store::open(
            ProjectKey::new(&root, StoreChannel::Dev).unwrap(),
            OpenMode::Initialize,
        )
        .unwrap();
        let owner = TaskMachine::new(&store)
            .create("t", "recover historical command", "owner")
            .unwrap();
        let previous = "639fa5c3fa0e4f36b552dcc17e727ab7";
        let other = "807c167ab81346ffbb9389dc8326dd6c";
        let current = boot_id().unwrap();
        let observe = |db: &rusqlite::Connection, actor: &str, reference: &str, boot: &str| {
            lifecycle::event_tx(
                db,
                "t",
                "NATIVE_COMMAND_STARTED",
                json!({"channel_id":actor,"ref":reference}),
            )?;
            lifecycle::event_tx(
                db,
                "t",
                "NATIVE_COMMAND_PROCESS",
                json!({"ref":reference,"process_identity":{"boot_id":boot}}),
            )
        };
        let credential = store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='PLANNING',revision=11 WHERE task_id='t'", [])?;
            let credential = channels::issue_tx(db, "t", &owner, channels::Principal::Coordinator)?;
            let actor = &credential.channel_id;
            observe(db, actor, "native-command:sibling", previous)?;
            db.execute("INSERT INTO runtime_requests VALUES ('t','raster',?,'outside_command','digest',?)",
                (actor, json!({"complete":false,"tool_call_ref":"native-command:lost","wait_supported":false,"argv":["node"]}).to_string()))?;
            lifecycle::event_tx(db, "t", "NATIVE_COMMAND_STARTED",
                json!({"channel_id":actor,"ref":"native-command:lost","argv":["node"]}))?;
            lifecycle::event_tx(db, "t", "NATIVE_COMMAND_RECOVERED", json!({"channel_id":actor,
                "request_key":"raster","ref":"native-command:lost","handle_state":"unknown",
                "outcome":"unknown","replayed":false,
                "leader_observation":"identity_unavailable","process_identity":null}))?;
            Ok(credential)
        }).unwrap();
        let actor = &credential.channel_id;
        let settle = |known: fn(&str) -> bool| {
            resettle_row_with_boot(&store, "t", actor, "raster", false, known).unwrap()
        };
        assert_eq!(settle(|_| true), Resettled::Left, "live bridge");
        store
            .write(|db| {
                channels::revoke_tx(db, actor)?;
                db.execute(
                    "UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?",
                    [actor],
                )?;
                observe(db, "another-channel", "native-command:other", other)?;
                Ok(())
            })
            .unwrap();
        let witness = |actor, key, current| {
            store
                .read(|db| {
                    legacy_command_boot::previous_bridge_boot(
                        db,
                        "t",
                        actor,
                        key,
                        "native-command:lost",
                        current,
                    )
                })
                .unwrap()
        };
        assert_eq!(
            witness(actor, "raster", &current).as_deref(),
            Some(previous)
        );
        assert_eq!(witness(actor, "raster", previous), None, "same boot");
        assert_eq!(witness(actor, "foreign-request", &current), None);
        assert_eq!(witness("another-channel", "raster", &current), None);
        assert_eq!(settle(|_| false), Resettled::Left, "no local boot witness");
        let ambiguous = store
            .write(|db| observe(db, actor, "native-command:contradiction", other))
            .unwrap();
        assert_eq!(
            settle(|_| true),
            Resettled::Left,
            "contradictory bridge boot"
        );
        store.write(|db| {
            db.execute("DELETE FROM runtime_events WHERE id=?", [ambiguous])?;
            let old: String = db.query_row("SELECT attempt_id FROM delegation_provisioning WHERE channel_id=?", [actor], |r| r.get(0))?;
            db.execute("UPDATE delegation_provisioning SET attempt_id='wrong-attempt' WHERE channel_id=?", [actor])?;
            assert!(legacy_command_boot::previous_bridge_boot(db, "t", actor, "raster", "native-command:lost", &current)?.is_none());
            db.execute("UPDATE delegation_provisioning SET attempt_id=? WHERE channel_id=?", (&old, actor))?;
            assert_eq!(lifecycle::automatic::require_settled_execution(db, "t").unwrap_err().code(), "native_outside_outcome_unknown");
            Ok(())
        }).unwrap();
        assert_eq!(
            settle(|boot| boot == "639fa5c3fa0e4f36b552dcc17e727ab7"),
            Resettled::Settled
        );
        let receipt = receipt(&store, "raster");
        assert_eq!(receipt["settled"], true);
        assert_eq!(receipt["complete"], false);
        assert_eq!(receipt["outcome"], "unknown");
        assert!(receipt["exit_code"].is_null());
        assert!(!cortex_core::scheduler::retry::action_outcome_known(
            &receipt
        ));
        store
            .read(|db| lifecycle::automatic::require_settled_execution(db, "t"))
            .unwrap();
        assert_eq!(settle(|_| true), Resettled::Left, "idempotent");
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn busy_writer_preserves_read_only_lease_until_channel_revocation() {
        let root = std::env::temp_dir().join(crate::native_effects::identity().unwrap());
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        let key = ProjectKey::new(&root, StoreChannel::Dev).unwrap();
        let store = Store::open(key.clone(), OpenMode::Initialize).unwrap();
        let owner = TaskMachine::new(&store)
            .create("t", "read-only command", "owner")
            .unwrap();
        let c = store.write(|db| {
            db.execute_batch(
                "UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t';
                 INSERT INTO runtime_nodes VALUES ('t',1,'node','worker-backend-dev','Inspect','[]','[]','execution','running','a',NULL);",
            )?;
            lifecycle::event_tx(db, "t", "PLAN_ACCEPTED", json!({
                "revision":1,"plan":{"tasks":[{"id":"node","read_only":true}]}
            }))?;
            let c = channels::issue_tx(db, "t", &owner, channels::Principal::Worker { assignment: "a" })?;
            channels::bind_session_tx(db, &c, "session")?;
            Ok(c)
        }).unwrap();
        drop(store);
        let ex = StoreExecutor::open(key).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let (live, revoked) = rt.block_on(async {
            let actor = c.clone();
            let identity = recv(
                ex.read(move |db| {
                    channels::authenticate(db, &actor.channel_id, actor.secret(), true)
                })
                .unwrap(),
            )
            .await
            .unwrap();
            assert!(identity.read_only);
            let readonly = crate::native_engine_policy::read_only(&identity);
            let renew = || {
                authorize(
                    &ex,
                    &c,
                    "auto",
                    &[],
                    readonly,
                    "native-command:test",
                    AuthorityPhase::Running,
                    None,
                )
            };
            // Hold a real writer transaction until the monitor's deadline or a reply.
            let (entered, busy) = tokio::sync::oneshot::channel();
            let (release, gate) = std::sync::mpsc::channel();
            let writer = ex
                .write(move |_| {
                    entered.send(()).unwrap();
                    gate.recv_timeout(Duration::from_secs(10))
                        .map_err(|_| CoreError::Refused("writer_gate_timeout"))
                })
                .unwrap();
            busy.await.unwrap();
            let live = tokio::time::timeout(Duration::from_secs(1), renew()).await;
            release.send(()).unwrap();
            recv(writer).await.unwrap();

            let channel = c.channel_id.clone();
            recv(
                ex.write(move |db| channels::revoke_tx(db, &channel))
                    .unwrap(),
            )
            .await
            .unwrap();
            (live, renew().await)
        });
        drop(ex);
        std::fs::remove_dir_all(root).unwrap();
        assert!(matches!(
            revoked,
            Err(CoreError::Refused("channel_authority_refused"))
        ));
        live.expect("a busy writer blocked read-only lease renewal")
            .unwrap();
    }

    fn row(db: &rusqlite::Connection, op: &str, key: &str, value: Value) -> CoreResult<()> {
        db.execute(
            "INSERT INTO runtime_requests VALUES ('t',?,'gone-channel',?,'d',?)",
            (key, op, value.to_string()),
        )?;
        Ok(())
    }
    fn receipt(store: &Store, key: &str) -> Value {
        store
            .read(|db| {
                let raw: String = db.query_row(
                    "SELECT result_json FROM runtime_requests WHERE request_key=?",
                    [key],
                    |r| r.get(0),
                )?;
                Ok(serde_json::from_str(&raw)?)
            })
            .unwrap()
    }
    /// The two observed shapes of a missing program (the supervisor's execvp report,
    /// and a shell's exit 127) name it; other failures and odd names do not.
    #[test]
    fn a_missing_program_is_named_with_the_search_path_it_was_looked_up_on() {
        let execvp = missing_program_hint(
            Some(1),
            &[b"cortex: execvp npm: No such file or directory\n"],
        )
        .unwrap();
        assert_eq!(execvp["code"], "program_not_found");
        assert_eq!(execvp["program"], "npm");
        assert!(execvp["explanation"]
            .as_str()
            .unwrap()
            .contains("~/.cargo/bin"));
        for (output, program) in [
            (&b"sh: 1: cargo: not found\n"[..], "cargo"),
            (b"bash: line 1: pnpm: command not found\n", "pnpm"),
            (b"/usr/bin/env: 'node': No such file or directory\n", "node"),
        ] {
            let hint = missing_program_hint(Some(127), &[output]).unwrap();
            assert_eq!(hint["program"], program, "{hint}");
        }
        assert!(missing_program_hint(Some(1), &[b"sh: 1: cargo: not found\n"]).is_none());
        assert!(missing_program_hint(Some(0), &[b"ok\n"]).is_none());
        assert!(
            missing_program_hint(Some(127), &[b"cat: notes.txt: No such file or directory\n"])
                .is_none()
        );
        let odd = missing_program_hint(Some(127), &[b"sh: 1: a b c $(x): not found\n"]).unwrap();
        assert!(odd["program"].is_null());
    }
    /// A launch refused before its payload was released records why (a fixed code) on
    /// the receipt, and its stage timings (numbers) on the finish event only.
    #[test]
    fn a_not_started_receipt_names_its_cause_and_keeps_timings_out_of_the_reply() {
        let root = std::env::temp_dir().join(format!(
            "command-cause-{}",
            crate::native_effects::identity().unwrap()
        ));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let key = ProjectKey::new(&root, StoreChannel::Dev).unwrap();
        let store = Store::open(key, OpenMode::Initialize).unwrap();
        TaskMachine::new(&store)
            .create("t", "cause", "owner")
            .unwrap();
        let timings = json!({"digest_ms":3,"tree_walk_ms":160,"probe_ms":12});
        store
            .write(|db| {
                row(
                    db,
                    "command_run",
                    "refused",
                    json!({"complete":false,
                    "tool_call_ref":"native-command:refused","argv":["cargo","test"]}),
                )?;
                native_commands::settle_unrecorded_tx(
                    db,
                    "t",
                    "gone-channel",
                    "refused",
                    Some("native-command:refused"),
                    "command_not_started",
                    None,
                    "payload_never_released",
                    Some(&launch_cause("sandbox_unavailable:setup_timeout")),
                    &timings,
                )
            })
            .unwrap();
        let settled = receipt(&store, "refused");
        assert_eq!(settled["failure"], "command_not_started");
        assert_eq!(settled["cause"], "sandbox_unavailable:setup_timeout");
        assert!(settled["timings"].is_null(), "{settled}");
        let observation: Value = store
            .read(|db| {
                let raw: String = db.query_row(
                    "SELECT json_extract(payload_json,'$.receipt.observation') FROM runtime_events
                    WHERE type='NATIVE_COMMAND_FINISHED'",
                    [],
                    |r| r.get(0),
                )?;
                Ok(serde_json::from_str(&raw)?)
            })
            .unwrap();
        assert_eq!(observation["timings"], timings);
        assert_eq!(observation["cause"], "sandbox_unavailable:setup_timeout");
        // A settlement without a caller cause (recovery) still names why.
        store
            .write(|db| {
                row(
                    db,
                    "command_run",
                    "recovered",
                    json!({"complete":false,
                    "tool_call_ref":"native-command:recovered","argv":["cargo","test"]}),
                )?;
                native_commands::settle_unrecorded_tx(
                    db,
                    "t",
                    "gone-channel",
                    "recovered",
                    Some("native-command:recovered"),
                    "command_not_started",
                    None,
                    "not_launched",
                    None,
                    &Value::Null,
                )
            })
            .unwrap();
        assert_eq!(receipt(&store, "recovered")["cause"], "not_launched");
        // Only fixed codes are kept; anything else is reduced to one generic cause.
        assert_eq!(
            launch_cause("bad cause /home/x"),
            "sandbox_preparation_failed"
        );
        assert_eq!(store_cause(&CoreError::Refused("busy")), "store_busy");
        assert_eq!(
            store_cause(&CoreError::Refused("access_changed")),
            "refused:access_changed"
        );
        assert_eq!(
            supervisor::preparation_cause(&std::io::Error::other(
                "native_command_sandbox_unavailable: project_tree_limit"
            )),
            "sandbox_unavailable:project_tree_limit"
        );
        assert_eq!(
            supervisor::preparation_cause(&std::io::Error::from(
                std::io::ErrorKind::PermissionDenied
            )),
            "preparation_io_PermissionDenied"
        );
        drop(store);
        std::fs::remove_dir_all(&root).unwrap();
    }
    async fn sleeper() -> tokio::process::Child {
        Command::new("/bin/sleep")
            .arg("30")
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    }
    async fn end(mut child: tokio::process::Child) {
        child.kill().await.unwrap();
        child.wait().await.unwrap();
    }

    #[tokio::test]
    async fn orphaned_receipts_settle_only_once_their_process_is_provably_gone() {
        let root = std::env::temp_dir().join(format!(
            "command-resettle-{}",
            crate::native_effects::identity().unwrap()
        ));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let key = ProjectKey::new(&root, StoreChannel::Dev).unwrap();
        let store = Store::open(key, OpenMode::Initialize).unwrap();
        TaskMachine::new(&store)
            .create("t", "resettle", "owner")
            .unwrap();
        let dir = directory(&store, "t");
        cortex_core::store::locks::private_directory(&store.key().directory().join("t"), true)
            .unwrap();
        cortex_core::store::locks::private_directory(&dir, true).unwrap();
        // A supervisor (alive, then gone) whose payload group outlives it.
        let supervisor_process = sleeper().await;
        let payload = sleeper().await;
        let identity = supervisor::identity(supervisor_process.id().unwrap()).unwrap();
        let handle = json!({"reference":"native-command:supervised","identity":identity,"status":"s.status",
            "stop":"s.stop","output":"s.bin","id":"lo_s","argv":["/bin/true"],"cwd":"/","profile":"development",
            "mode":"development","denied":[]});
        let status = json!({"ref":"native-command:supervised","supervisor":identity,"state":"ready",
            "group":payload.id().unwrap()});
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join("s.status"))
            .unwrap();
        std::io::Write::write_all(&mut file, status.to_string().as_bytes()).unwrap();
        drop(file);
        // An outside command with a recorded, live process.
        let outside = sleeper().await;
        let outside_identity = json!({"pid":outside.id().unwrap(),"boot_id":boot_id().unwrap(),
            "start_ticks":std::fs::read_to_string(format!("/proc/{}/stat",outside.id().unwrap())).unwrap()
                .rsplit_once(") ").unwrap().1.split_whitespace().nth(19).unwrap().parse::<u64>().unwrap()});
        store.write(|db| {
            // A launch whose call ended (refused, channel gone) before a supervisor was bound.
            row(db, "command_run", "lost-launch", json!({"complete":false,"tool_call_ref":"native-command:lost","argv":["npm","run","typecheck"]}))?;
            row(db, "command_run", "in-flight", json!({"complete":false,"tool_call_ref":"native-command:flying","argv":["/bin/true"]}))?;
            row(db, "command_run", "supervised", json!({"complete":false,"tool_call_ref":"native-command:supervised","argv":["/bin/true"],"handle":handle}))?;
            row(db, "outside_command", "outside-live", json!({"complete":false,"mode":"auto","tool_call_ref":"native-command:outside","argv":["/bin/true"],"wait_supported":true}))?;
            lifecycle::event_tx(db, "t", "NATIVE_COMMAND_PROCESS", json!({"ref":"native-command:outside","process_identity":outside_identity}))?;
            row(db, "outside_command", "outside-unlaunched", json!({"complete":false,"mode":"auto"}))?;
            Ok(())
        }).unwrap();
        let unknown = |store: &Store| {
            store
                .read(|db| cortex_core::lifecycle::automatic::require_settled_execution(db, "t"))
                .err()
                .map(|e| e.code().to_owned())
        };
        assert_eq!(
            unknown(&store).as_deref(),
            Some("native_outside_outcome_unknown")
        );
        let busy = std::collections::BTreeSet::new();
        let flight = native_commands::Flight::new("native-command:flying");
        let (settled, left) = resettle(&store, &busy, false).unwrap();
        assert_eq!((settled, left.len()), (2, 2), "{left:?}");
        assert_eq!(
            receipt(&store, "lost-launch")["failure"],
            "command_not_started"
        );
        assert_eq!(
            receipt(&store, "lost-launch")["settlement_evidence"],
            "no_supervisor_bound"
        );
        assert_eq!(
            receipt(&store, "outside-unlaunched")["settlement_evidence"],
            "not_launched"
        );
        for key in ["in-flight", "supervised", "outside-live"] {
            assert_ne!(receipt(&store, key)["settled"], true, "{key} may still run");
        }
        // The supervisor is gone but its payload's process group is not.
        end(supervisor_process).await;
        drop(flight);
        end(outside).await;
        let (settled, left) = resettle(&store, &busy, false).unwrap();
        assert_eq!((settled, left.len()), (2, 1), "{left:?}");
        assert_eq!(
            receipt(&store, "in-flight")["failure"],
            "command_not_started"
        );
        assert_eq!(
            receipt(&store, "outside-live")["failure"],
            "outcome_not_recorded"
        );
        assert_eq!(
            receipt(&store, "outside-live")["settlement_evidence"],
            "process_group_gone"
        );
        let lost = super::status(&store, "t", "gone-channel", "native-command:outside").unwrap();
        assert_eq!(
            lost["structuredContent"]["tool_call_ref"],
            "native-command:outside"
        );
        assert_eq!(lost["structuredContent"]["outcome"], "unknown");
        assert_eq!(lost["structuredContent"]["complete"], false);
        assert!(lost["structuredContent"]["exit_code"].is_null());
        assert_ne!(receipt(&store, "supervised")["settled"], true);
        assert_eq!(
            unknown(&store).as_deref(),
            Some("native_outside_outcome_unknown")
        );
        end(payload).await;
        assert_eq!(resettle(&store, &busy, false).unwrap(), (1, Vec::new()));
        let supervised = receipt(&store, "supervised");
        assert_eq!(
            supervised["settlement_evidence"],
            "supervisor_and_process_group_gone"
        );
        assert_eq!(supervised["outcome"], "unknown");
        // Nothing open is left: close-as-is, repair and resume are no longer refused.
        assert_eq!(unknown(&store), None);
        store.read(|db| {
            assert_eq!(db.query_row("SELECT count(*) FROM runtime_requests WHERE json_extract(result_json,'$.complete') IS 1",[],|r|r.get::<_,i64>(0))?, 0);
            assert_eq!(db.query_row("SELECT count(*) FROM runtime_events WHERE type='NATIVE_COMMAND_FINISHED'",[],|r|r.get::<_,i64>(0))?, 5);
            Ok(())
        }).unwrap();
        // A second pass records nothing again.
        assert_eq!(resettle(&store, &busy, true).unwrap(), (0, Vec::new()));
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn finished_status_after_process_exit_is_imported_once() {
        let root = std::env::temp_dir().join(format!(
            "command-live-import-{}",
            crate::native_effects::identity().unwrap()
        ));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let key = ProjectKey::new(&root, StoreChannel::Dev).unwrap();
        let store = Store::open(key.clone(), OpenMode::Initialize).unwrap();
        TaskMachine::new(&store)
            .create("t", "Fixture", "owner")
            .unwrap();
        let dir = directory(&store, "t");
        cortex_core::store::locks::private_directory(&store.key().directory().join("t"), true)
            .unwrap();
        cortex_core::store::locks::private_directory(&dir, true).unwrap();
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let identity = supervisor::identity(child.id()).unwrap();
        let actor = "gone-channel";
        let reference = "native-command:finished";
        let status_path = dir.join("f.status");
        let handle = json!({"reference":reference,"identity":identity,"status":"f.status",
            "stop":"f.stop","output":"f.bin","id":"lo_f","argv":["/bin/true"],"cwd":"/",
            "profile":"outside_confirmed","mode":"auto","wait_supported":true,
            "late":"f-late.bin","late_id":"lo_f-late"});
        supervisor::publish(
            &status_path,
            &json!({
                "ref":reference, "supervisor":identity, "state":"ready",
            }),
        )
        .unwrap();
        let mut status = json!({"ref":reference,"supervisor":identity,"state":"finished",
            "launched":true,"output_complete":true,"exit_code":0,"signal":null,"failure":null,
            "hash":"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855","byte_count":0});
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join("f.bin"))
            .unwrap();
        let observed = observe_process(&dir, &handle, |pid| {
            assert_eq!(supervisor::identity(pid), Some(identity.clone()));
            supervisor::publish(&status_path, &status).unwrap();
            child.kill().unwrap();
            child.wait().unwrap();
            supervisor::identity(pid)
        })
        .unwrap();
        assert_eq!(observed, status);
        store
            .write(|db| {
                lifecycle::event_tx(
                    db,
                    "t",
                    "NATIVE_COMMAND_STARTED",
                    json!({"ref":reference,"channel_id":actor}),
                )?;
                row(
                    db,
                    "outside_command",
                    "finished",
                    json!({"complete":false,"tool_call_ref":reference,"handle":handle,"wait_supported":true}),
                )
            })
            .unwrap();

        status["ref"] = json!("native-command:other");
        supervisor::publish(&status_path, &status).unwrap();
        import_finished(&store, "t", actor, reference).unwrap();
        assert_ne!(receipt(&store, "finished")["settled"], true);
        status["ref"] = json!(reference);
        status["supervisor"]["start_ticks"] = json!(0);
        supervisor::publish(&status_path, &status).unwrap();
        import_finished(&store, "t", actor, reference).unwrap();
        assert_ne!(receipt(&store, "finished")["settled"], true);
        status["supervisor"] = identity;
        status.as_object_mut().unwrap().remove("failure");
        supervisor::publish(&status_path, &status).unwrap();
        import_finished(&store, "t", actor, reference).unwrap();
        assert!(receipt(&store, "finished")["exit_code"].is_null());
        status["failure"] = Value::Null;
        supervisor::publish(&status_path, &status).unwrap();
        std::fs::write(dir.join("f.bin"), "changed").unwrap();
        assert!(matches!(
            import_finished(&store, "t", actor, reference),
            Err(CoreError::Refused("output_integrity_mismatch"))
        ));
        assert_ne!(receipt(&store, "finished")["settled"], true);
        std::fs::write(dir.join("f.bin"), "").unwrap();
        import_unobserved(&store, "t", "another-channel", reference, false).unwrap();
        import_unobserved(&store, "t", actor, reference, true).unwrap();
        let flight = native_commands::Flight::new(reference);
        import_unobserved(&store, "t", actor, reference, false).unwrap();
        assert_eq!(
            super::status(&store, "t", actor, reference).unwrap()["structuredContent"]["settled"],
            false
        );
        drop(flight);
        import_unobserved(&store, "t", actor, reference, false).unwrap();
        store.write(|db| {
            db.execute_batch("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t';
                INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]','[]','execution','running','a',NULL);
                INSERT INTO delegation_provisioning(idempotency_key,task_id,attempt_id,role_id,step,status,channel_id,engine_session_ref,owner_epoch,created_at,updated_at)
                  VALUES ('a','t','attempt','worker-backend-dev','ready','ready','gone-channel','session',1,'now','now');
                INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,attempt_id,owner_epoch,issued_at)
                  VALUES ('gone-channel','fixture','t','thread','worker','attempt',1,'now');")?;
            let worker = channels::Identity {
                task: "t".into(),
                attempt: "attempt".into(),
                principal: "thread".into(),
                epoch: 1,
                role: "worker".into(),
                profile: Some("worker-backend-dev".into()),
                stage: Some("execution".into()),
                read_only: false,
                assignment: Some("a".into()),
                session: Some("session".into()),
            };
            let result = lifecycle::waits::request_command_tx(
                db, &worker, actor, "session", reference, "explicit-wait",
            )?;
            assert_eq!(result["state"], "exited");
            assert_eq!(result["exit_code"], 0);
            assert!(lifecycle::waits::current_tx(db, "t", "a")?.is_none());
            assert_eq!(db.query_row(
                "SELECT count(*) FROM runtime_events WHERE type='NATIVE_COMMAND_STARTED'", [],
                |r| r.get::<_, i64>(0),
            )?, 1);
            Ok(())
        }).unwrap();
        assert_eq!(
            super::status(&store, "t", actor, reference).unwrap()["structuredContent"]["exit_code"],
            0
        );
        import_unobserved(&store, "t", actor, reference, false).unwrap();
        drop(store);

        let store = Store::open(key, OpenMode::Initialize).unwrap();
        assert_eq!(
            resettle(&store, &Default::default(), true).unwrap(),
            (0, Vec::new())
        );
        let finished = receipt(&store, "finished");
        assert_eq!(finished["settled"], true);
        assert_eq!(finished["complete"], true);
        assert_eq!(finished["exit_code"], 0);
        store
            .read(|db| {
                assert_eq!(
                    db.query_row("SELECT count(*) FROM runtime_open_commands", [], |r| r
                        .get::<_, i64>(0))?,
                    0
                );
                assert_eq!(
                    db.query_row(
                        "SELECT count(*) FROM runtime_events WHERE type='NATIVE_COMMAND_FINISHED'",
                        [],
                        |r| r.get::<_, i64>(0)
                    )?,
                    1
                );
                Ok(())
            })
            .unwrap();
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_finished_supervisor_settles_with_its_recorded_exit_and_busy_commands_are_left() {
        let root = std::env::temp_dir().join(format!(
            "command-resettle-finished-{}",
            crate::native_effects::identity().unwrap()
        ));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let key = ProjectKey::new(&root, StoreChannel::Dev).unwrap();
        let store = Store::open(key, OpenMode::Initialize).unwrap();
        TaskMachine::new(&store)
            .create("t", "resettle", "owner")
            .unwrap();
        let dir = directory(&store, "t");
        cortex_core::store::locks::private_directory(&store.key().directory().join("t"), true)
            .unwrap();
        cortex_core::store::locks::private_directory(&dir, true).unwrap();
        let identity = json!({"pid":1,"boot_id":boot_id().unwrap(),"start_ticks":0});
        let handle = json!({"reference":"native-command:done","identity":identity,"status":"f.status",
            "stop":"f.stop","output":"f.bin","id":"lo_f","argv":["/bin/false"],"cwd":"/","profile":"read_only",
            "mode":"development","denied":[]});
        // The recorded output no longer matches: the exit is known, the receipt is not.
        let status = json!({"ref":"native-command:done","supervisor":identity,"state":"finished",
            "exit_code":3,"signal":null,"failure":null,"hash":"0","byte_count":0});
        for (name, body) in [("f.status", status.to_string()), ("f.bin", String::new())] {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(dir.join(name))
                .unwrap();
            std::io::Write::write_all(&mut file, body.as_bytes()).unwrap();
        }
        store.write(|db| {
            row(db, "command_run", "done", json!({"complete":false,"tool_call_ref":"native-command:done","argv":["/bin/false"],"handle":handle}))?;
            row(db, "command_run", "observed", json!({"complete":false,"tool_call_ref":"native-command:observed","argv":["/bin/true"]}))?;
            Ok(())
        }).unwrap();
        let busy = std::collections::BTreeSet::from(["native-command:observed".to_owned()]);
        assert_eq!(resettle(&store, &busy, false).unwrap(), (1, Vec::new()));
        let done = receipt(&store, "done");
        assert_eq!(done["settled"], true);
        assert_eq!(done["complete"], false);
        assert_eq!(done["exit_code"], 3);
        assert_eq!(done["failure"], "outcome_not_recorded");
        assert_eq!(done["settlement_evidence"], "supervisor_finished");
        assert_ne!(receipt(&store, "observed")["settled"], true);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn the_watchdog_settles_a_hung_observer_only_after_its_supervisor_finished_long_ago() {
        let root = std::env::temp_dir().join(format!(
            "command-resettle-hung-{}",
            crate::native_effects::identity().unwrap()
        ));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let key = ProjectKey::new(&root, StoreChannel::Dev).unwrap();
        let store = Store::open(key, OpenMode::Initialize).unwrap();
        TaskMachine::new(&store)
            .create("t", "resettle", "owner")
            .unwrap();
        let dir = directory(&store, "t");
        cortex_core::store::locks::private_directory(&store.key().directory().join("t"), true)
            .unwrap();
        cortex_core::store::locks::private_directory(&dir, true).unwrap();
        let identity = json!({"pid":1,"boot_id":boot_id().unwrap(),"start_ticks":0});
        let handle = json!({"reference":"native-command:hung","identity":identity,"status":"h.status",
            "stop":"h.stop","output":"h.bin","id":"lo_h","argv":["/bin/false"],"cwd":"/","profile":"read_only",
            "mode":"development","denied":[]});
        let status = json!({"ref":"native-command:hung","supervisor":identity,"state":"finished",
            "exit_code":3,"signal":null,"failure":null,"hash":"0","byte_count":0});
        for (name, body) in [("h.status", status.to_string()), ("h.bin", String::new())] {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(dir.join(name))
                .unwrap();
            std::io::Write::write_all(&mut file, body.as_bytes()).unwrap();
        }
        store.write(|db| {
            row(db, "command_run", "hung", json!({"complete":false,"tool_call_ref":"native-command:hung","argv":["/bin/false"],"handle":handle}))?;
            Ok(())
        }).unwrap();
        let busy = std::collections::BTreeSet::from(["native-command:hung".to_owned()]);
        assert!(!eligible_for_resettle(
            &store,
            &busy,
            "t",
            "gone-channel",
            "hung",
            Some("native-command:hung"),
        ));
        // The observer may still be about to settle it: left alone.
        assert_eq!(resettle(&store, &busy, false).unwrap().0, 0);
        assert_ne!(receipt(&store, "hung")["settled"], true);
        let old = std::time::SystemTime::now() - Duration::from_secs(600);
        OpenOptions::new()
            .write(true)
            .open(dir.join("h.status"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(eligible_for_resettle(
            &store,
            &busy,
            "t",
            "gone-channel",
            "hung",
            Some("native-command:hung"),
        ));
        assert_eq!(resettle(&store, &busy, false).unwrap().0, 1);
        let hung = receipt(&store, "hung");
        assert_eq!(hung["settled"], true);
        assert_eq!(hung["failure"], "outcome_not_recorded");
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cortex_store_hint_points_guarded_commands_at_the_file_tools() {
        let argv = json!(["/bin/sh", "-c", "echo x > .cortex/x"]);
        let out: &[&[u8]] = &[b"sh: 1: cannot create .cortex/x: Read-only file system"];
        let hint = cortex_store_hint("guarded", &argv, out).unwrap();
        assert!(hint["next"].as_str().unwrap().contains("project_write"));
        assert!(cortex_store_hint("development", &argv, out).is_some());
        assert!(cortex_store_hint("auto", &argv, out).is_none());
        assert!(
            cortex_store_hint("guarded", &json!(["ls"]), &[b"Read-only file system"]).is_none()
        );
    }
    #[test]
    fn nested_sandbox_hint_names_the_route_the_profile_actually_has() {
        let bwrap: &[u8] = b"bwrap: No permissions to create a new namespace, likely because the kernel does not allow non-privileged user namespaces.\n";
        let writer = nested_sandbox_hint("development", &[bwrap, b""]).unwrap();
        assert_eq!(writer["code"], "nested_sandbox_denied");
        assert_eq!(writer["outside_command"], "offered");
        assert_eq!(
            nested_sandbox_hint(
                "guarded",
                &[
                    b"",
                    b"[0101/1:FATAL:zygote_host_impl_linux.cc] No usable sandbox!"
                ]
            )
            .unwrap()["outside_command"],
            "offered"
        );
        assert_eq!(
            nested_sandbox_hint(
                "read_only",
                &[b"unshare: unshare failed: Operation not permitted"]
            )
            .unwrap()["outside_command"],
            "offered"
        );
        assert_eq!(
            nested_sandbox_hint(
                "worktree_read_only",
                &[b"unshare: unshare failed: Operation not permitted"]
            )
            .unwrap()["outside_command"],
            "offered"
        );
        assert_eq!(
            nested_sandbox_hint(
                "codex_scratch",
                &[b"unshare: unshare failed: Operation not permitted"]
            )
            .unwrap()["outside_command"],
            "offered"
        );
        assert!(
            nested_sandbox_hint("git_context", &[bwrap]).unwrap()["outside_command"]
                == "not_offered"
        );
        assert!(nested_sandbox_hint(
            "development",
            &[b"bwrap is mentioned", b"no namespaces here"]
        )
        .is_none());
    }

    #[test]
    fn privilege_hint_names_root_refused_in_the_sandbox() {
        let sudo: &[u8] = b"sudo: The \"no new privileges\" flag is set, which prevents sudo from running as root.\n";
        let writer = privilege_hint("development", &[b"", sudo]).unwrap();
        assert_eq!(writer["code"], "privilege_refused_in_sandbox");
        assert!(writer["next"].as_str().unwrap().contains("on the host"));
        let reader = privilege_hint("read_only", &[sudo]).unwrap();
        assert!(reader["next"]
            .as_str()
            .unwrap()
            .contains("cannot run privileged"));
        assert!(privilege_hint("development", &[b"sudo apt install make"]).is_none());
    }

    #[test]
    fn recovered_outside_work_set_uses_only_original_observations() {
        let root = std::env::temp_dir().join(format!(
            "outside-check-recover-{}",
            crate::native_effects::identity().unwrap()
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        let store = Store::open(
            ProjectKey::new(&root, StoreChannel::Dev).unwrap(),
            OpenMode::Initialize,
        )
        .unwrap();
        TaskMachine::new(&store)
            .create("t", "recover outside check", "owner")
            .unwrap();
        let dir = directory(&store, "t");
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .unwrap();
        let paths = vec!["input".to_owned()];
        std::fs::write(root.join("input"), "original").unwrap();
        let original = crate::native_work_set::digest(&root, &paths).unwrap();
        for (index, evidence) in [
            json!([original, original]),
            serde_json::Value::Null,
            json!([original, "a".repeat(64)]),
        ]
        .into_iter()
        .enumerate()
        {
            let reference = format!("native-command:outside{index}");
            let key = format!("outside{index}");
            let filename = format!("{key}.bin");
            let mut file = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(dir.join(&filename))
                .unwrap();
            let (hash, size) = native_commands::fingerprint(&mut file).unwrap();
            let handle = json!({"reference":reference,"identity":{"pid":123},"status":format!("{key}.status"),
                "stop":"never.stop","output":filename,"id":key,"argv":["npm","test"],"cwd":root,
                "profile":"outside_confirmed","mode":"auto","late":"unused.late","work_set":["assigned",paths]});
            let status = json!({"ref":reference,"supervisor":handle["identity"],"state":"finished",
                "launched":true,"output_complete":true,"exit_code":0,"signal":null,"failure":null,
                "hash":hash,"byte_count":size,"work_set_observation":evidence});
            supervisor::publish(&dir.join(handle["status"].as_str().unwrap()), &status).unwrap();
            store
                .write(|db| {
                    row(
                        db,
                        "outside_command",
                        &key,
                        json!({"complete":false,"tool_call_ref":reference,"handle":handle}),
                    )?;
                    lifecycle::event_tx(
                        db,
                        "t",
                        "NATIVE_COMMAND_STARTED",
                        json!({"ref":reference}),
                    )?;
                    Ok(())
                })
                .unwrap();
            assert!(matches!(
                resettle_row(&store, "t", "gone-channel", &key, true).unwrap(),
                Resettled::Settled
            ));
            let binding = || {
                crate::native_work_set::binding_at_submission(
                    &store,
                    "t",
                    "assigned",
                    &reference,
                    &mut Default::default(),
                )
                .unwrap()
            };
            assert_eq!(binding().is_some(), index == 0);
            std::fs::write(root.join("input"), "new").unwrap();
            assert!(binding().is_none());
        }
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn phase_timings_keep_only_bounded_numeric_fixed_names() {
        let mut raw = serde_json::Map::new();
        raw.insert("admission_ms".into(), json!(7));
        raw.insert("bad name_ms".into(), json!(1));
        raw.insert("text_ms".into(), json!("x"));
        raw.insert("no_suffix".into(), json!(1));
        for n in 0..40 {
            raw.insert(
                format!("{}_ms", "p".repeat(n % 5 + 1) + &"q".repeat(n / 5)),
                json!(n),
            );
        }
        let kept = phase_timings(&Value::Object(raw));
        assert!(kept.len() <= PHASE_LIMIT);
        assert!(!kept.contains_key("bad name_ms") && !kept.contains_key("text_ms"));
        assert!(!kept.contains_key("no_suffix"));
        assert!(phase_timings(&json!(null)).is_empty());
    }
    #[test]
    fn settled_receipt_carries_nested_sandbox_hint_from_the_output_tail() {
        let root = std::env::temp_dir().join(format!(
            "command-nested-hint-{}",
            crate::native_effects::identity().unwrap()
        ));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let key = ProjectKey::new(&root, StoreChannel::Dev).unwrap();
        let store = Store::open(key, OpenMode::Initialize).unwrap();
        TaskMachine::new(&store)
            .create("t", "nested", "owner")
            .unwrap();
        let dir = directory(&store, "t");
        cortex_core::store::locks::private_directory(&store.key().directory().join("t"), true)
            .unwrap();
        cortex_core::store::locks::private_directory(&dir, true).unwrap();
        // The denial lands after more than 64 KiB of ordinary output.
        let mut body = vec![b'.'; 200_000];
        body.extend_from_slice(b"\nbwrap: No permissions to create a new namespace\n");
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join("n.bin"))
            .unwrap();
        std::io::Write::write_all(&mut file, &body).unwrap();
        let (hash, size) = native_commands::fingerprint(&mut file).unwrap();
        let handle = json!({"reference":"native-command:nested","identity":{},"status":"n.status",
            "stop":"n.stop","output":"n.bin","id":"lo_n","argv":["bwrap","--unshare-user","--ro-bind","/","/","--","/usr/bin/true"],
            "cwd":"/","profile":"development","mode":"development","denied":[]});
        let status = json!({"state":"finished","exit_code":1,"signal":null,"failure":null,"hash":hash,"byte_count":size,
            "phase_ms":{"admission_ms":3,"process_wait_ms":9}});
        store
            .write(|db| {
                row(db, "command_run", "nested", json!({"complete":false,"tool_call_ref":"native-command:nested","handle":handle}))?;
                lifecycle::event_tx(db, "t", "NATIVE_COMMAND_STARTED", json!({"ref":"native-command:nested"}))?;
                Ok(())
            })
            .unwrap();
        let digest = "a".repeat(64);
        let scope = vec!["src/**".to_owned()];
        let value = settle(
            &store,
            "t",
            "gone-channel",
            "nested",
            &handle,
            &status,
            None,
            None,
            Some(("fixture-assignment", &scope, &digest, &digest)),
        )
        .unwrap();
        assert_eq!(value["exit_code"], 1);
        let binding = store
            .read(|db| lifecycle::worker_checks::work_set_record(db, "t", "native-command:nested"))
            .unwrap()
            .unwrap();
        assert_eq!(binding["assignment_ref"], "fixture-assignment");
        assert_eq!(binding["work_set"], json!(scope));
        assert_eq!(value["complete"], true);
        assert_eq!(value["output_truncated"], true);
        let payload: String = store
            .read(|db| Ok(db.query_row("SELECT payload_json FROM runtime_events WHERE task_id='t' AND type='NATIVE_COMMAND_FINISHED'", [], |r| r.get(0))?))
            .unwrap();
        let event: Value = serde_json::from_str(&payload).unwrap();
        let timings = &event["receipt"]["observation"]["timings"];
        assert_eq!(timings["admission_ms"], 3);
        assert_eq!(timings["process_wait_ms"], 9);
        assert!(timings["settle_prepare_ms"].is_u64() && timings["commit_wait_ms"].is_u64());
        assert_eq!(value["nested_sandbox"]["outside_command"], "offered");
        assert_eq!(
            receipt(&store, "nested")["nested_sandbox"]["code"],
            "nested_sandbox_denied"
        );
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn only_transient_prestart_causes_are_retried() {
        for c in [
            "supervisor_spawn_failed",
            "preparation_io_NotFound",
            "sandbox_unavailable:command_hardlink_changed",
        ] {
            assert!(prestart_retryable(Some(c)), "{c}");
        }
        for c in [
            "preparation_io_PermissionDenied",
            "sandbox_unavailable:landlock_unavailable",
            "refused:access_changed",
        ] {
            assert!(!prestart_retryable(Some(c)), "{c}");
        }
        assert!(!prestart_retryable(None));
    }
}

#[cfg(test)]
mod timeout_tests {
    use super::*;

    /// Measured: an integration script hung 8.3 hours and a whole-project search hit 30
    /// minutes twice. A worker command without timeout_seconds is stopped at 20 minutes,
    /// and its receipt names the limit and how to give a longer run its own.
    #[test]
    fn a_default_time_limit_hit_returns_a_clear_timeout_receipt() {
        assert_eq!(DEFAULT_COMMAND_TIMEOUT_SECONDS, 1200);
        let mut receipt = json!({"failure":"timeout","settled":true,"complete":false});
        timeout_receipt(
            &mut receipt,
            &json!({"timeout_seconds":1200,"timeout_default":true}),
        );
        assert_eq!(
            receipt["timeout"],
            json!({"limit_seconds":1200,"default":true})
        );
        let message = receipt["message"].as_str().unwrap();
        assert!(message.contains("1200 seconds (the default when timeout_seconds is omitted)"));
        assert!(message.contains("larger timeout_seconds"));
        let mut explicit = json!({"failure":"timeout"});
        timeout_receipt(
            &mut explicit,
            &json!({"timeout_seconds":5400,"timeout_default":false}),
        );
        assert_eq!(explicit["timeout"]["default"], false);
        assert!(!explicit["message"].as_str().unwrap().contains("default"));
    }
}
