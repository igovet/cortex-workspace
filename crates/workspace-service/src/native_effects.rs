//! Host effects. Never accepts a model's project digest or command pass flag.
use crate::{
    machine::files::revision,
    native_command_live::{command_path, ignored_directories, Profile, Sandbox},
};
use cortex_core::{
    lifecycle::completion::{
        admit_restart_record, canonical_restart_record, is_test_fast_argv, test_fast_failure_line,
        EvidenceSnapshot, RestartAdmission, RestartRecordSource, MAX_RESTART_RECORDS,
        RESTART_RECORD_PREFIX,
    },
    lifecycle::release_qualification::{RustFailure, MAX_RUST_FAILURES, RUST_FAILURE_PREFIX},
    CoreError, CoreResult,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs::File,
    io::Read,
    os::{
        fd::AsRawFd,
        unix::{fs::MetadataExt, process::ExitStatusExt},
    },
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
};
const OUTPUT: usize = 1024 * 1024;
/// Bounds of one Git listing used to observe the project (its paths, index, ignored
/// directories and ignored files). A dependency or build folder can hold most of a
/// project's files, so these are far above `OUTPUT`; a listing past either bound is
/// reported (`project_unobservable_too_many_paths`, or unavailable), never truncated.
const LISTING_OUTPUT: usize = 256 * 1024 * 1024;
const LISTING_DEADLINE: Duration = Duration::from_secs(120);
// Leave startup/cleanup margin above a 900-second bounded build or test step.
pub(super) const VERIFICATION_DEADLINE: Duration = Duration::from_secs(20 * 60);
pub(super) fn identity() -> CoreResult<String> {
    let mut bytes = [0u8; 32];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(revision(&bytes))
}
fn refused() -> CoreError {
    CoreError::Refused("native_effect_unavailable")
}
#[derive(Default)]
pub(super) struct Output {
    pub code: Option<i32>,
    /// The terminating signal when the direct child was reaped by one (no exit code).
    pub signal: Option<i32>,
    pub complete: bool,
    pub truncated: bool,
    failure: Option<&'static str>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    test_fast_failures: String,
    /// Bounded restart failure records (`RESTART_RECORD_PREFIX`) kept from the full
    /// stream of both pipes, whatever the raw prefix retained; empty when none.
    pub(super) restart_failures: String,
    pub(super) rust_test_failures: Vec<RustFailure>,
}
impl Output {
    pub(super) fn test_fast_failure_lines(&self) -> impl Iterator<Item = &str> {
        self.test_fast_failures.lines()
    }
}
/// How long a finished command's output may take to reach its end.
const DRAIN: Duration = Duration::from_secs(30);
async fn drain(
    mut stream: impl AsyncRead + Unpin,
    limit: usize,
    scan: Scan,
) -> std::io::Result<(Vec<u8>, bool, TestFastFailures)> {
    let mut kept = Vec::new();
    let mut buffer = vec![0; 64 * 1024];
    let mut truncated = false;
    let mut stages = TestFastFailures {
        scan,
        ..TestFastFailures::default()
    };
    loop {
        let n = stream.read(&mut buffer).await?;
        if n == 0 {
            break;
        }
        let take = n.min(limit - kept.len());
        kept.extend_from_slice(&buffer[..take]);
        truncated |= take < n;
        if scan != Scan::Off {
            stages.push(&buffer[..n]);
        }
    }
    Ok((kept, truncated, stages))
}

/// What `drain` collects from a pipe besides its raw prefix.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Scan {
    /// Nothing (an ordinary command).
    Off,
    /// Restart failure records only (the stdout of a test-fast run).
    RestartOnly,
    /// Stage records, Rust failures and restart records (the stderr of a test-fast run).
    #[default]
    Full,
}

/// Collect only bounded stage, Rust-failure and restart records while draining a
/// verifier pipe, including after the raw prefix fills. Raw output and its
/// completeness are unchanged.
#[derive(Default)]
struct TestFastFailures {
    scan: Scan,
    line: Vec<u8>,
    overlong: bool,
    /// The overlong line began with the restart marker (its content was not kept).
    overlong_restart: bool,
    records: String,
    count: usize,
    rust: Vec<RustFailure>,
    /// Distinct well-formed restart records, at most `MAX_RESTART_RECORDS`. When more
    /// arrive, a more important record (see `restart_record_rank`) displaces the least
    /// important kept one; the loss is counted either way.
    restart: Vec<String>,
    /// The priority rank of each kept record, parallel to `restart`.
    restart_ranks: Vec<u8>,
    restart_dropped: usize,
    restart_rejected: usize,
}

fn begins_with_restart_marker(head: &[u8], more: &[u8]) -> bool {
    let marker = RESTART_RECORD_PREFIX.as_bytes();
    head.iter()
        .chain(more)
        .take(marker.len())
        .copied()
        .eq(marker.iter().copied())
}

impl TestFastFailures {
    fn push(&mut self, bytes: &[u8]) {
        for part in bytes.split_inclusive(|b| *b == b'\n') {
            let end = part.ends_with(b"\n");
            let fragment = &part[..part.len() - usize::from(end)];
            if !self.overlong {
                if self.line.len() + fragment.len() <= 600 {
                    self.line.extend_from_slice(fragment);
                } else {
                    self.overlong = true;
                    self.overlong_restart = begins_with_restart_marker(&self.line, fragment);
                }
            }
            if end {
                if self.overlong {
                    self.restart_rejected += usize::from(self.overlong_restart);
                } else {
                    let finished = std::mem::take(&mut self.line);
                    match std::str::from_utf8(&finished) {
                        Ok(line) => self.line_done(line),
                        Err(_) => {
                            self.restart_rejected +=
                                usize::from(begins_with_restart_marker(&finished, &[]));
                        }
                    }
                    self.line = finished;
                }
                self.line.clear();
                self.overlong = false;
                self.overlong_restart = false;
            }
        }
    }

    fn line_done(&mut self, line: &str) {
        if line.starts_with(RESTART_RECORD_PREFIX) {
            // Only the typed canonical form of a record a test may write is kept: never the
            // input text, and never a `capture_overflow`/`excerpt_overflow` note, which only
            // the runtime writes.
            match canonical_restart_record(line, RestartRecordSource::Producer) {
                None => self.restart_rejected += 1,
                Some(record) => match admit_restart_record(
                    &mut self.restart,
                    &mut self.restart_ranks,
                    record,
                    MAX_RESTART_RECORDS,
                ) {
                    RestartAdmission::Duplicate | RestartAdmission::Kept => {}
                    RestartAdmission::Displaced | RestartAdmission::Dropped => {
                        self.restart_dropped += 1;
                    }
                },
            }
        } else if self.scan == Scan::Full {
            if self.count < 40 && test_fast_failure_line(line) {
                self.records.push_str(line);
                self.records.push('\n');
                self.count += 1;
            } else if let Some(failure) = line
                .strip_prefix(RUST_FAILURE_PREFIX)
                .and_then(|json| serde_json::from_str::<RustFailure>(json).ok())
                .filter(RustFailure::valid)
            {
                if self.rust.len() < MAX_RUST_FAILURES && !self.rust.contains(&failure) {
                    self.rust.push(failure);
                }
            }
        }
    }
}

/// The restart records of both pipes as retained text: distinct records in order
/// (stdout first), at most `MAX_RESTART_RECORDS`, then one line saying how many valid
/// records did not fit and how many marked lines were refused (hostile, garbled or
/// overlong). Empty when neither pipe carried the marker.
fn restart_text(first: &TestFastFailures, second: &TestFastFailures) -> String {
    let mut kept: Vec<String> = Vec::new();
    let mut ranks: Vec<u8> = Vec::new();
    let mut dropped = first.restart_dropped + second.restart_dropped;
    for record in first.restart.iter().chain(&second.restart) {
        match admit_restart_record(&mut kept, &mut ranks, record.clone(), MAX_RESTART_RECORDS) {
            RestartAdmission::Duplicate | RestartAdmission::Kept => {}
            RestartAdmission::Displaced | RestartAdmission::Dropped => dropped += 1,
        }
    }
    let rejected = first.restart_rejected + second.restart_rejected;
    let mut text = String::new();
    for record in &kept {
        text.push_str(record);
        text.push('\n');
    }
    if dropped > 0 || rejected > 0 {
        text.push_str(&format!(
            "{RESTART_RECORD_PREFIX}capture_overflow dropped={dropped} rejected={rejected}\n"
        ));
    }
    text
}
async fn capture(
    cmd: Command,
    deadline: Duration,
    cancel: tokio::sync::watch::Receiver<bool>,
) -> CoreResult<Output> {
    capture_limited(cmd, deadline, cancel, OUTPUT, false).await
}
#[cfg(test)]
type ProcessSpawnObserver = Box<dyn Fn(&std::process::Command) + Send + Sync>;

#[cfg(test)]
tokio::task_local! {
    pub(super) static PROCESS_SPAWN_OBSERVER: ProcessSpawnObserver;
}

/// Test-only observation of the exact budget decision one verifier invocation made. The
/// caller scopes it around that invocation, so it is invocation-local input, not a
/// name-keyed registry: it binds the real-slice smoke's membership and finalization to
/// this acquisition, and only a genuinely observed `None` may report unbudgeted coverage.
#[cfg(test)]
#[derive(Clone, Default)]
pub(super) struct AcquisitionLog(std::sync::Arc<std::sync::Mutex<Option<Option<Acquired>>>>);

#[cfg(test)]
#[derive(Clone)]
pub(super) struct Acquired {
    pub(super) slice: String,
    pub(super) observation:
        std::sync::Arc<crate::native_command_budget::settlement_probe::Observation>,
}

#[cfg(test)]
impl AcquisitionLog {
    fn record(&self, acquired: Option<&Acquired>) {
        *self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(acquired.cloned());
    }

    pub(super) fn decision(&self) -> Option<Option<Acquired>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

#[cfg(test)]
tokio::task_local! {
    pub(super) static ACQUISITION_OBSERVER: AcquisitionLog;
}

/// `capture` keeping at most `limit` bytes of each stream (the rest is drained and
/// the output marked truncated, so incomplete).
pub(super) async fn capture_limited(
    cmd: Command,
    deadline: Duration,
    cancel: tokio::sync::watch::Receiver<bool>,
    limit: usize,
    retain_test_fast_failures: bool,
) -> CoreResult<Output> {
    capture_with_shutdown(
        cmd,
        deadline,
        cancel,
        limit,
        retain_test_fast_failures,
        None,
    )
    .await
}

async fn capture_with_shutdown(
    mut cmd: Command,
    deadline: Duration,
    mut cancel: tokio::sync::watch::Receiver<bool>,
    limit: usize,
    retain_test_fast_failures: bool,
    mut shutdown: Option<tokio::sync::watch::Receiver<bool>>,
) -> CoreResult<Output> {
    use crate::native_driver::verification::{admit_launch, SERVICE_STOPPED};

    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    cmd.process_group(0);
    #[cfg(test)]
    let _ = crate::native_driver::verification::BEFORE_PROCESS_SPAWN
        .try_with(|before_spawn| before_spawn(cmd.as_std()));
    let mut child = {
        let _admitted = admit_launch(shutdown.as_ref())?;
        let cancelled = cancel.borrow();
        if *cancelled {
            return Ok(Output {
                failure: Some("stop_origin_unknown"),
                ..Output::default()
            });
        }
        cmd.spawn().map_err(|e| {
            if e.raw_os_error() == Some(libc::ENOTSUP) {
                CoreError::Refused("native_verification_sandbox_unavailable")
            } else {
                refused()
            }
        })?
    };
    let pid = child.id().ok_or_else(refused)?;
    // Prefer this runtime-run command as an OOM victim, best effort; the kernel's
    // actual choice is not guaranteed. Failure does not prevent launch.
    let _ = crate::native_command_scope::prefer_as_oom_victim(pid);
    #[cfg(test)]
    let _ = PROCESS_SPAWN_OBSERVER.try_with(|observe| observe(cmd.as_std()));
    let out = tokio::spawn(drain(
        child.stdout.take().unwrap(),
        limit,
        if retain_test_fast_failures {
            Scan::RestartOnly
        } else {
            Scan::Off
        },
    ));
    let err = tokio::spawn(drain(
        child.stderr.take().unwrap(),
        OUTPUT.min(limit),
        if retain_test_fast_failures {
            Scan::Full
        } else {
            Scan::Off
        },
    ));
    let status = tokio::select! {
        biased;
        s = tokio::time::timeout(deadline, child.wait()) => match s {
            Ok(Ok(status)) => Ok(status),
            Ok(Err(_)) => Err("command_wait_failed"),
            Err(_) => Err("command_timeout"),
        },
        // Only the caller with a matching admitted stop request can name its source.
        _ = async { while !*cancel.borrow_and_update() { if cancel.changed().await.is_err() { std::future::pending::<()>().await; } } } => Err("stop_origin_unknown"),
        _ = async {
            if let Some(stop) = &mut shutdown {
                let _ = stop.wait_for(|stopping| *stopping).await;
            } else {
                std::future::pending::<()>().await;
            }
        } => child.try_wait().ok().flatten().ok_or(SERVICE_STOPPED),
    };
    let (code, signal, failure) = match status {
        Ok(status) => match status.code() {
            Some(code) => (Some(code), None, None),
            None => (None, status.signal(), Some("command_signalled")),
        },
        Err(reason) => {
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            };
            let _ = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
            (None, None, Some(reason))
        }
    };
    // Restricted verifier descendants cannot escape their process group.
    unsafe {
        libc::kill(-(pid as i32), libc::SIGKILL);
    };
    let mut out = out;
    let mut err = err;
    // The streams end once the last writer is gone. One second was too short under
    // host load: a passing verifier command (exit 0) was recorded with its output
    // unavailable, so its outcome unknown, and the task replanned (2026-11-21).
    let drained = tokio::time::timeout(DRAIN, async {
        Ok::<_, CoreError>((
            (&mut out)
                .await
                .map_err(|_| refused())?
                .map_err(|_| refused())?,
            (&mut err)
                .await
                .map_err(|_| refused())?
                .map_err(|_| refused())?,
        ))
    })
    .await;
    match drained {
        Ok(Ok(((stdout, a, out_scan), (stderr, b, test_fast)))) => Ok(Output {
            code,
            signal,
            complete: code.is_some() && !a && !b,
            truncated: a || b,
            failure: failure.or((a || b).then_some("command_output_limit")),
            stdout,
            stderr,
            restart_failures: restart_text(&out_scan, &test_fast),
            test_fast_failures: test_fast.records,
            rust_test_failures: test_fast.rust,
        }),
        _ => {
            out.abort();
            err.abort();
            Ok(Output {
                code,
                signal,
                complete: false,
                truncated: true,
                failure: failure.or(Some("command_output_unavailable")),
                stdout: vec![],
                stderr: vec![],
                test_fast_failures: String::new(),
                restart_failures: String::new(),
                rust_test_failures: Vec::new(),
            })
        }
    }
}
fn command(root: &Path, argv: &[String]) -> Command {
    let mut c = Command::new(&argv[0]);
    c.args(&argv[1..])
        .current_dir(root)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", "/nonexistent")
        .env("LANG", "C.UTF-8")
        // The service's own private temp directory (`service_tmp`), never the system /tmp.
        .env("TMPDIR", std::env::temp_dir())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_OPTIONAL_LOCKS", "0");
    c
}
#[cfg(test)]
pub(super) async fn verify(root: PathBuf, argv: &[String]) -> CoreResult<Value> {
    let (_cancel, receiver) = tokio::sync::watch::channel(false);
    verify_cancelled(root, argv, receiver).await
}
pub(super) async fn verify_cancelled(
    root: PathBuf,
    argv: &[String],
    cancel: tokio::sync::watch::Receiver<bool>,
) -> CoreResult<Value> {
    verify_in(root, argv, cancel, None).await
}
pub(super) async fn verify_worktree(
    root: PathBuf,
    logical: PathBuf,
    argv: &[String],
    cancel: tokio::sync::watch::Receiver<bool>,
) -> CoreResult<Value> {
    verify_worktree_with_deadline(root, logical, argv, cancel, VERIFICATION_DEADLINE).await
}

async fn verify_worktree_with_deadline(
    root: PathBuf,
    logical: PathBuf,
    argv: &[String],
    cancel: tokio::sync::watch::Receiver<bool>,
    deadline: Duration,
) -> CoreResult<Value> {
    let r = root.clone();
    let sandbox = tokio::task::spawn_blocking(move || {
        crate::native_command_sandbox::Sandbox::prepare_worktree(&r, &logical, &[])
    })
    .await
    .map_err(|_| refused())?
    .map_err(|_| CoreError::Refused("native_verification_sandbox_unavailable"))?;
    let command = verifier_command(&sandbox, argv, None)?;
    run_verifier(command, root, argv, cancel, deadline).await
}
/// An early check can use a persistent Cargo target writable only by that check.
/// A target below the checkout is a write grant of the checkout. The project cache
/// of a linked worktree uses the cache variable the confinement policy already honors.
pub(super) async fn verify_early(
    root: PathBuf,
    logical: Option<PathBuf>,
    argv: &[String],
    target: Option<PathBuf>,
    cancel: tokio::sync::watch::Receiver<bool>,
    deadline: Duration,
) -> CoreResult<Value> {
    let Some(target) = target else {
        return match logical {
            Some(logical) => {
                verify_worktree_with_deadline(root, logical, argv, cancel, deadline).await
            }
            None => verify_with_deadline(root, argv, cancel, None, deadline).await,
        };
    };
    let (r, t) = (root.clone(), target.clone());
    let sandbox = tokio::task::spawn_blocking(move || {
        let mut environment = crate::tool_path::environment();
        let mut writes = Vec::new();
        let inside = match (t.canonicalize(), r.canonicalize()) {
            (Ok(t), Ok(r)) => t.starts_with(r),
            _ => false,
        };
        if inside {
            writes.push(t);
        } else {
            environment.insert(
                crate::native_command_live::policy::EARLY_TARGET_ENV.into(),
                t.into_os_string(),
            );
        }
        match logical {
            Some(logical) => {
                Sandbox::prepare_worktree_with_environment(&r, &logical, &writes, &[], environment)
            }
            None => {
                Sandbox::with_environment(&r, Profile::ReadOnly, &writes, &[], false, environment)
            }
        }
    })
    .await
    .map_err(|_| refused())?
    .map_err(|_| CoreError::Refused("native_verification_sandbox_unavailable"))?;
    let command = verifier_command(&sandbox, argv, Some(target))?;
    run_verifier(command, root, argv, cancel, deadline).await
}
pub(super) async fn verify_cargo(
    root: PathBuf,
    logical: Option<PathBuf>,
    argv: &[String],
    selection: &crate::native_cargo::Selection,
    mode: crate::native_cargo::Mode,
    cancel: tokio::sync::watch::Receiver<bool>,
) -> CoreResult<Value> {
    let physical = root.clone();
    let worktree = logical.is_some();
    let rebuild = mode == crate::native_cargo::Mode::Rebuild;
    let (mut sandbox, target_granted) = tokio::task::spawn_blocking(move || match logical {
        Some(logical) => Ok::<_, std::io::Error>((
            crate::native_command_sandbox::Sandbox::prepare_worktree(&physical, &logical, &[])?,
            false,
        )),
        None => {
            let writes = if rebuild {
                Vec::new()
            } else {
                ignored_directories(&physical)?
            };
            let granted = writes.iter().any(|path| path == &physical.join("target"));
            Ok((
                Sandbox::prepare(&physical, Profile::ReadOnly, &writes, &[], false)?,
                granted,
            ))
        }
    })
    .await
    .map_err(|_| refused())?
    .map_err(|_| CoreError::Refused("native_verification_sandbox_unavailable"))?;
    let private_target = cargo_target_private(worktree, rebuild, target_granted);
    let target = if private_target {
        let target = sandbox.scratch().join("target");
        sandbox.set_environment("CARGO_INCREMENTAL", "0".into());
        target
    } else {
        root.join("target")
    };
    sandbox.set_environment("CARGO_TARGET_DIR", target.clone().into_os_string());
    sandbox.set_environment("CARGO_BUILD_BUILD_DIR", target.clone().into_os_string());
    let actual = selection.instrumented(argv);
    let command = sandbox.command(&actual)?;
    if !crate::native_cargo::is_pinned_cargo(&command) {
        if rebuild {
            return Err(CoreError::Refused("cargo_build_tool_changed"));
        }
        return run_verifier(
            Command::from(sandbox.command(argv)?),
            root,
            argv,
            cancel,
            VERIFICATION_DEADLINE,
        )
        .await;
    }
    let started = tokio::time::Instant::now();
    let build = selection.build_only(argv);
    let compiled = run_verifier(
        Command::from(sandbox.command(&build)?),
        root.clone(),
        argv,
        cancel.clone(),
        VERIFICATION_DEADLINE,
    )
    .await?;
    if compiled["observation"]["complete"] != true || compiled["observation"]["exit_code"] != 0 {
        return Ok(compiled);
    }
    let build_ref = compiled["tool_call_ref"].clone();
    let (compiled_root, compiled_target, selected) =
        (root.clone(), target.clone(), selection.clone());
    let memory_wait = Duration::from_millis(
        compiled["observation"]["memory_wait"]["waited_ms"]
            .as_u64()
            .unwrap_or(0),
    );
    let before = tokio::task::spawn_blocking(move || {
        crate::native_cargo::artifact(&compiled, &compiled_root, &compiled_target, &selected)
    })
    .await
    .ok()
    .flatten();
    if *cancel.borrow() {
        return Err(CoreError::Refused("stop_origin_unknown"));
    }
    let remaining = VERIFICATION_DEADLINE
        .checked_sub(started.elapsed().saturating_sub(memory_wait))
        .ok_or(CoreError::Refused("command_timeout"))?;
    let mut receipt = run_verifier(
        Command::from(command),
        root.clone(),
        argv,
        cancel,
        remaining,
    )
    .await?;
    let (output, actual_target, selected) = (receipt.clone(), target.clone(), selection.clone());
    let after = tokio::task::spawn_blocking(move || {
        crate::native_cargo::artifact(&output, &root, &actual_target, &selected)
    })
    .await
    .ok()
    .flatten();
    if let Some(mut built) = before {
        if after.as_ref().is_some_and(|artifact| {
            artifact["fresh"] == true
                && artifact["binary_path"] == built["binary_path"]
                && crate::native_cargo::same_artifact(artifact, &built)
                && crate::native_cargo::launched_harness(
                    &receipt, &target, artifact, argv, selection,
                )
        }) {
            built["private_target"] = json!(private_target);
            built["build_ref"] = build_ref;
            built["build_exit"] = json!(0);
            receipt["cargo_artifact"] = built;
        }
    }
    // Cargo's verbose command lines can include local compiler or runner
    // arguments. The receipt keeps the selected digests and ordinary diagnostics.
    if let Some(stderr) = receipt["observation"]["stderr"].as_str() {
        receipt["observation"]["stderr"] = json!(stderr
            .split_inclusive('\n')
            .filter(|line| !line.trim_start().starts_with("Running `"))
            .collect::<String>());
    }
    if rebuild
        && receipt["observation"]["complete"] == true
        && receipt["observation"]["exit_code"] == 0
        && receipt["cargo_artifact"]["fresh"] != false
    {
        receipt["observation"]["complete"] = json!(false);
        receipt["observation"]["failure"] = json!("cargo_artifact_unobservable");
    }
    Ok(receipt)
}

fn cargo_target_private(worktree: bool, rebuild: bool, target_granted: bool) -> bool {
    worktree || rebuild || !target_granted
}
/// Repository wrappers must use a target the verifier can actually write.
fn verifier_command(
    sandbox: &Sandbox,
    argv: &[String],
    checkout_target: Option<PathBuf>,
) -> CoreResult<Command> {
    let target = checkout_target.unwrap_or_else(|| sandbox.scratch().join("target"));
    let mut command = Command::from(sandbox.command(argv)?);
    command
        .env("CORTEX_BUILD_MOUNT", "")
        .env("CARGO_TARGET_DIR", target);
    Ok(command)
}

/// Production uses the owner's resolved tool path; tests can supply a fixture environment.
async fn verify_in(
    root: PathBuf,
    argv: &[String],
    cancel: tokio::sync::watch::Receiver<bool>,
    environment: Option<BTreeMap<OsString, OsString>>,
) -> CoreResult<Value> {
    verify_with_deadline(root, argv, cancel, environment, VERIFICATION_DEADLINE).await
}

fn is_test_fast(argv: &[String]) -> bool {
    is_test_fast_argv(argv.iter().map(String::as_str))
}

async fn verify_with_deadline(
    root: PathBuf,
    argv: &[String],
    cancel: tokio::sync::watch::Receiver<bool>,
    environment: Option<BTreeMap<OsString, OsString>>,
    deadline: Duration,
) -> CoreResult<Value> {
    let r = root.clone();
    let (sandbox, target) = tokio::task::spawn_blocking(move || {
        let environment = environment.unwrap_or_else(crate::tool_path::environment);
        // A HOME-rooted project is itself the owner's broad host view. Do not
        // recursively enumerate its ignored directories or secret index before
        // entering the read-only system profile. That scan is both unnecessary
        // for this profile and can fail or become very expensive on a large HOME.
        let home_is_root = environment
            .get(std::ffi::OsStr::new("HOME"))
            .and_then(|home| std::path::Path::new(home).canonicalize().ok())
            .is_some_and(|home| home == r.canonicalize().unwrap_or_else(|_| r.clone()));
        if home_is_root {
            Ok::<_, std::io::Error>((Sandbox::system_verifier(&r, environment)?, None))
        } else {
            let ignored = ignored_directories(&r)?;
            let target = r.join("target");
            let writable_target = ignored.contains(&target).then_some(target);
            Ok((
                Sandbox::with_environment(
                    &r,
                    Profile::ReadOnly,
                    &ignored,
                    &[],
                    false,
                    environment,
                )?,
                writable_target,
            ))
        }
    })
    .await
    .map_err(|_| refused())?
    .map_err(|_| CoreError::Refused("native_verification_sandbox_unavailable"))?;
    run_verifier(
        verifier_command(&sandbox, argv, target)?,
        root,
        argv,
        cancel,
        deadline,
    )
    .await
}

pub(super) async fn run_verifier(
    command: Command,
    root: PathBuf,
    argv: &[String],
    cancel: tokio::sync::watch::Receiver<bool>,
    deadline: Duration,
) -> CoreResult<Value> {
    run_verifier_with_placement(
        command,
        root,
        argv,
        cancel,
        deadline,
        VerifierPlacement::Local,
    )
    .await
}

/// The child here is the shared-verification Docker client. The daemon starts
/// the workload in its own memory-limited container, not in the service unit.
pub(super) async fn run_container_verifier(
    command: Command,
    root: PathBuf,
    argv: &[String],
    cancel: tokio::sync::watch::Receiver<bool>,
    deadline: Duration,
) -> CoreResult<Value> {
    run_verifier_with_placement(
        command,
        root,
        argv,
        cancel,
        deadline,
        VerifierPlacement::Container,
    )
    .await
}

enum VerifierPlacement {
    Local,
    Container,
}

async fn run_verifier_with_placement(
    command: Command,
    root: PathBuf,
    argv: &[String],
    cancel: tokio::sync::watch::Receiver<bool>,
    deadline: Duration,
    placement: VerifierPlacement,
) -> CoreResult<Value> {
    use crate::native_driver::verification::{shutdown_fence, SERVICE_STOPPED};

    // A standalone service or separately contained workload can run without a slice.
    // A heavy local verifier in an installed controller unit cannot.
    // Admission waits for headroom before starting the process's execution clock.
    let mut shutdown = shutdown_fence();
    let headroom = tokio::select! {
        biased;
        _ = async {
            if let Some(stop) = &mut shutdown {
                let _ = stop.wait_for(|stopping| *stopping).await;
            } else {
                std::future::pending::<()>().await;
            }
        } => return Err(CoreError::Refused(SERVICE_STOPPED)),
        headroom = crate::native_resources::slice_headroom(&cancel) => headroom?,
    };
    if *cancel.borrow() {
        return Err(CoreError::Refused("stop_origin_unknown"));
    }
    let budget = tokio::task::spawn_blocking(crate::native_command_budget::acquire)
        .await
        .ok()
        .flatten();
    if budget.is_none()
        && matches!(placement, VerifierPlacement::Local)
        && crate::native_command_scope::own_cgroup()
            .as_deref()
            .is_some_and(|group| crate::native_command_budget::requires_budget(argv, group))
    {
        return Err(CoreError::Refused(
            crate::native_command_scope::PLACEMENT_UNAVAILABLE,
        ));
    }
    // Publish this exact decision before the budget moves into settlement, so a test can
    // bind the slice and its finish to the invocation it observed.
    #[cfg(test)]
    {
        let acquired = budget.as_ref().map(|budget| {
            let (slice, observation) = budget.acquisition();
            Acquired {
                slice: slice.to_owned(),
                observation,
            }
        });
        let _ = ACQUISITION_OBSERVER.try_with(|log| log.record(acquired.as_ref()));
    }
    run_verifier_settle(
        command, root, argv, cancel, deadline, shutdown, headroom, budget,
    )
    .await
}

/// Runs one verifier invocation after its budget decision: the child joins `budget`
/// when one was supplied, capture records its status, and that same budget settles the
/// receipt. Production supplies the budget it acquired; the deterministic fixture
/// regression supplies its fixture through this exact path.
async fn run_verifier_settle(
    mut command: Command,
    root: PathBuf,
    argv: &[String],
    cancel: tokio::sync::watch::Receiver<bool>,
    deadline: Duration,
    shutdown: Option<tokio::sync::watch::Receiver<bool>>,
    headroom: Option<(Duration, &'static str)>,
    budget: Option<crate::native_command_budget::Budget>,
) -> CoreResult<Value> {
    use crate::native_driver::verification::SERVICE_STOPPED;

    if let Some(budget) = &budget {
        budget.join_on_exec(&mut command);
    }
    let limit = budget.as_ref().map(|budget| budget.limit());
    let result = capture_with_shutdown(
        command,
        deadline,
        cancel,
        OUTPUT,
        is_test_fast(argv),
        shutdown,
    )
    .await;
    let outcome = match budget {
        Some(budget) => tokio::task::spawn_blocking(move || budget.finish())
            .await
            .ok(),
        None => None,
    };
    let oom = outcome.as_ref().filter(|outcome| outcome.oom_killed);
    let receipt = match result {
        Ok(o) => {
            let mut stderr = String::from_utf8_lossy(&o.stderr).into_owned();
            let mut failure = o.failure;
            let complete = o.complete && oom.is_none();
            if let Some(outcome) = oom {
                // The kernel killed a process of this command in its own budget: say so
                // instead of a bare signal, so retry follows the recorded outcome.
                stderr.push_str(&crate::native_command_budget::oom_notice(
                    outcome,
                    limit.unwrap_or_default(),
                ));
                failure = Some("command_out_of_memory");
            }
            let mut observation = json!({"complete":complete,"exit_code":o.code,"output_truncated":o.truncated,
                "failure":failure,"signal":o.signal,"stdout":String::from_utf8_lossy(&o.stdout),"stderr":stderr});
            if let Some((waited, reason)) = headroom {
                observation["memory_wait"] =
                    json!({"waited_ms":waited.as_millis() as u64,"reason":reason});
            }
            if !o.test_fast_failures.is_empty() {
                observation["test_fast_failures"] = json!(o.test_fast_failures);
            }
            if !o.restart_failures.is_empty() {
                observation["restart_failures"] = json!(o.restart_failures);
            }
            observation
        }
        Err(e) if e.code() == SERVICE_STOPPED => return Err(e),
        Err(e) => {
            json!({"complete":false,"exit_code":null,"output_truncated":false,"failure":e.code()})
        }
    };
    Ok(
        json!({"tool_call_ref":format!("native-command:{}",identity()?),
        "argv":argv,"cwd":root,"profile":"native-readonly-landlock","observation":receipt}),
    )
}
async fn git(root: &Path, args: &[&str]) -> CoreResult<Vec<u8>> {
    git_with_limit(root, args, LISTING_OUTPUT).await
}
pub(crate) async fn git_with_limit(
    root: &Path,
    args: &[&str],
    output_limit: usize,
) -> CoreResult<Vec<u8>> {
    let mut argv = vec![
        "/usr/bin/git".to_owned(),
        "-c".into(),
        "core.fsmonitor=false".into(),
        "-c".into(),
        "core.hooksPath=/dev/null".into(),
    ];
    argv.extend(args.iter().map(|s| s.to_string()));
    let (_cancel, receiver) = tokio::sync::watch::channel(false);
    let o = capture_limited(
        command(root, &argv),
        LISTING_DEADLINE,
        receiver,
        output_limit,
        false,
    )
    .await?;
    // A listing past its byte bound is reported as such: it never stands in, cut
    // short, for the whole project.
    if o.truncated && o.code == Some(0) {
        return Err(CoreError::Refused("project_unobservable_too_many_paths"));
    }
    if !o.complete || o.code != Some(0) {
        return Err(CoreError::Refused("project_revision_unavailable"));
    }
    Ok(o.stdout)
}
/// Availability probe is not retained as verification evidence.
pub(super) async fn plan_preflight(
    root: PathBuf,
    logical: Option<PathBuf>,
    canonical: &Value,
) -> CoreResult<()> {
    validate_plan_scope_availability(&root, canonical["tasks"].as_array().unwrap())?;
    if canonical["deliverable"] == cortex_core::lifecycle::plan::ANSWER {
        return Ok(());
    }
    checkout_preflight(root, logical, &canonical["verification"]).await
}

fn validate_plan_scope_availability(root: &Path, tasks: &[Value]) -> CoreResult<()> {
    fn depends(tasks: &[Value], id: &str, target: &str) -> bool {
        let mut visited = BTreeSet::new();
        let mut pending = vec![id];
        while let Some(id) = pending.pop() {
            if !visited.insert(id) {
                continue;
            }
            let node = tasks.iter().find(|n| n["id"] == id).unwrap();
            for parent in node["dependencies"].as_array().unwrap() {
                let parent = parent.as_str().unwrap();
                if parent == target {
                    return true;
                }
                pending.push(parent);
            }
        }
        false
    }
    for n in tasks {
        let scope = n["scope"].as_array().unwrap();
        if !cortex_core::scheduler::policy::plan_node_read_only(n) {
            for path in scope.iter().filter_map(Value::as_str) {
                if path.contains(['*', '?']) {
                    continue;
                }
                // Validate concrete scopes against the observed checkout. An ordered
                // writer can prepare a missing directory for its dependent.
                let parents = super::native_project::missing_parents(root, path, |parent| {
                    let covers = |scope: &[Value]| {
                        scope
                            .iter()
                            .filter_map(Value::as_str)
                            .any(|s| cortex_core::scheduler::policy::scope_covers(s, parent))
                    };
                    if covers(scope)
                        || tasks.iter().any(|w| {
                            !cortex_core::scheduler::policy::plan_node_read_only(w)
                                && covers(w["scope"].as_array().unwrap())
                                && depends(
                                    tasks,
                                    n["id"].as_str().unwrap(),
                                    w["id"].as_str().unwrap(),
                                )
                        })
                    {
                        Ok(())
                    } else {
                        Err(CoreError::Refused("plan_scope_missing_parent"))
                    }
                });
                if let Err(CoreError::Refused("plan_scope_missing_parent")) = parents {
                    return Err(CoreError::Refused("plan_scope_missing_parent"));
                }
            }
            continue;
        }
        for path in scope {
            let path = path.as_str().unwrap();
            if path.contains(['*', '?', '[']) || root.join(path).exists() {
                continue;
            }
            let writer = tasks.iter().any(|w| {
                !cortex_core::scheduler::policy::plan_node_read_only(w)
                    && (depends(tasks, n["id"].as_str().unwrap(), w["id"].as_str().unwrap())
                        || depends(tasks, w["id"].as_str().unwrap(), n["id"].as_str().unwrap()))
                    && w["scope"].as_array().unwrap().iter().any(|s| {
                        cortex_core::scheduler::policy::overlaps(path, s.as_str().unwrap())
                    })
            });
            if !writer {
                return Err(CoreError::Refused("read_only_scope_not_writable"));
            }
        }
    }
    Ok(())
}

/// Probe executables in the sparse worktree command namespace, not the broader
/// main-folder verifier. A successful probe counts only as availability.
pub(super) async fn checkout_preflight(
    root: PathBuf,
    logical: Option<PathBuf>,
    verification: &Value,
) -> CoreResult<()> {
    let Some(logical) = logical else {
        return verification_preflight(root, verification).await;
    };
    let commands = cortex_core::lifecycle::plan::verification(verification)?;
    if commands.is_empty() {
        return Ok(());
    }
    for argv in &commands {
        if let Some(spec) = crate::native_shared_verification::selection(argv)? {
            crate::native_shared_verification::preflight(&root, &spec).await?;
            continue;
        }
        cargo_target_preflight(root.clone(), Some(logical.clone()), argv).await?;
    }
    tokio::task::spawn_blocking(move || {
        let view = crate::native_command_sandbox::Sandbox::prepare_worktree(&root, &logical, &[])
            .map_err(|_| CoreError::Refused("native_verification_sandbox_unavailable"))?;
        for argv in commands {
            if crate::native_shared_verification::selection(&argv)?.is_some() { continue; }
            let mut programs = vec![argv[0].as_str()];
            if let Some(inner) = cortex_core::lifecycle::completion::launched_program(&argv)
                .filter(|p| !p.contains('/') || p.starts_with('/')) {
                programs.push(inner);
            }
            for program in programs {
                let mut child = view.command(&[
                    "/usr/bin/bash".into(), "-c".into(),
                    r#"case "$1" in */*) [ -f "$1" ] && [ -x "$1" ];; *) type -P -- "$1" >/dev/null;; esac || exit 42"#.into(),
                    "cortex-preflight".into(), program.into(),
                ])?.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn()?;
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                loop {
                    match child.try_wait()? {
                        Some(status) if status.success() => break,
                        // The sandboxed shell itself can exit 1. Only our probe's
                        // distinct code establishes a missing executable.
                        Some(status) if status.code() == Some(42) => return Err(CoreError::Refused("verification_executable_unavailable")),
                        Some(_) => return Err(CoreError::Refused("native_verification_sandbox_unavailable")),
                        None if std::time::Instant::now() >= deadline => {
                            let _ = child.kill();
                            let _ = child.wait();
                            return Err(CoreError::Refused("native_verification_sandbox_unavailable"));
                        }
                        None => std::thread::sleep(std::time::Duration::from_millis(10)),
                    }
                }
            }
        }
        Ok(())
    }).await.map_err(|_| CoreError::Refused("native_verification_sandbox_unavailable"))?
}

pub(super) async fn verification_preflight(root: PathBuf, verification: &Value) -> CoreResult<()> {
    // The same environment the verifier's launch takes: the owner's tool search path.
    verification_preflight_in(root, verification, crate::tool_path::environment()).await
}
async fn verification_preflight_in(
    root: PathBuf,
    verification: &Value,
    environment: BTreeMap<OsString, OsString>,
) -> CoreResult<()> {
    verification_preflight_checks(root, verification, environment, None).await
}

async fn verification_preflight_checks(
    root: PathBuf,
    verification: &Value,
    environment: BTreeMap<OsString, OsString>,
    qualification_deadline: Option<Duration>,
) -> CoreResult<()> {
    for argv in cortex_core::lifecycle::plan::verification(verification)? {
        if let Some(spec) = crate::native_shared_verification::selection(&argv)? {
            crate::native_shared_verification::preflight(&root, &spec).await?;
            continue;
        }
        // A launcher (`timeout 900 cargo ...`) finds its program on the same search
        // path the launcher itself was found on: both are probed, so a program the
        // verifier would not find is reported here, not as exit 127 at verification.
        let mut programs = vec![argv[0].clone()];
        // A relative inner path may be relative to a launcher-chosen directory
        // (`env -C dir ./x`); only bare names and absolute paths are probed.
        if let Some(inner) = cortex_core::lifecycle::completion::launched_program(&argv)
            .filter(|p| !p.contains('/') || p.starts_with('/'))
        {
            programs.push(inner.to_owned());
        }
        for program in programs {
            verification_program_available(&root, &program, &environment, qualification_deadline)
                .await?;
        }
        cargo_target_preflight(root.clone(), None, &argv).await?;
    }
    Ok(())
}

/// Check the exact target used by the first Cargo verification pass before any
/// test command is launched. The probe writes and removes one private marker in
/// `target`, so it establishes the sandbox's real write boundary without touching
/// source files or running the planned command.
async fn cargo_target_preflight(
    root: PathBuf,
    logical: Option<PathBuf>,
    argv: &[String],
) -> CoreResult<()> {
    if !cargo_target_check(argv) {
        return Ok(());
    }
    let physical = root.clone();
    let (sandbox, target_granted) = tokio::task::spawn_blocking(move || match logical {
        Some(logical) => Ok::<_, std::io::Error>((
            crate::native_command_sandbox::Sandbox::prepare_worktree(&physical, &logical, &[])?,
            false,
        )),
        None => {
            let writes = ignored_directories(&physical)?;
            let granted = writes.iter().any(|path| path == &physical.join("target"));
            Ok((
                Sandbox::prepare(&physical, Profile::ReadOnly, &writes, &[], false)?,
                granted,
            ))
        }
    })
    .await
    .map_err(|_| refused())?
    .map_err(|_| CoreError::Refused("native_verification_sandbox_unavailable"))?;
    let marker = identity()?;
    let target = if target_granted {
        root.join("target")
    } else {
        sandbox.scratch().join("target")
    };
    let mut command = Command::from(sandbox.command(&[
        "/bin/sh".into(),
        "-ec".into(),
        "set -C; mkdir -p \"$CARGO_TARGET_DIR\" && test -w \"$CARGO_TARGET_DIR\" && marker=\"$CARGO_TARGET_DIR/.cortex-target-$CORTEX_PROBE_ID\" && : >\"$marker\" && /bin/rm -f -- \"$marker\"".into(),
    ])?);
    command
        .env("CARGO_TARGET_DIR", target)
        .env("CORTEX_BUILD_MOUNT", "")
        .env("CORTEX_PROBE_ID", marker);
    let (_cancel, receiver) = tokio::sync::watch::channel(false);
    let receipt = run_verifier(
        command,
        root,
        &["cargo-target-preflight".into()],
        receiver,
        Duration::from_secs(10),
    )
    .await?;
    if receipt["observation"]["complete"] != true || receipt["observation"]["exit_code"] != 0 {
        return Err(CoreError::Refused("verification_target_unavailable"));
    }
    Ok(())
}

fn cargo_target_check(argv: &[String]) -> bool {
    let Some((program, args)) = argv.split_first() else {
        return false;
    };
    let name = Path::new(program)
        .file_name()
        .and_then(|name| name.to_str());
    match name {
        Some("cargo" | "cortex-xtask.sh") => true,
        Some("with-build-storage.sh") => {
            let args = if args.first().is_some_and(|arg| arg == "--worktree") {
                &args[1..]
            } else {
                args
            };
            args.first()
                .and_then(|arg| Path::new(arg).file_name())
                .is_some_and(|name| name == "cargo" || name == "cortex-xtask.sh")
        }
        _ => false,
    }
}

async fn verification_program_available(
    root: &Path,
    program: &str,
    environment: &BTreeMap<OsString, OsString>,
    qualification_deadline: Option<Duration>,
) -> CoreResult<()> {
    let root = root.to_path_buf();
    {
        let argv = [program.to_owned()];
        // A bare name resolves where the verifier's own launch resolves it: on the
        // sandbox's command search path (project tool directories, then the owner's
        // PATH), not a fixed system list. Relative search entries are not probed.
        let candidates: Vec<PathBuf> = if argv[0].contains('/') {
            vec![root.join(&argv[0])]
        } else {
            let path = command_path(&root, environment).unwrap_or_default();
            std::env::split_paths(&path)
                .filter(|directory| directory.is_absolute())
                .map(|directory| directory.join(&argv[0]))
                .filter(|p| p.is_file())
                .collect()
        };
        if candidates.is_empty() {
            return Err(CoreError::Refused("verification_executable_unavailable"));
        }
        let mut available = false;
        for executable in candidates {
            let (_cancel, receiver) = tokio::sync::watch::channel(false);
            let probe = verify_with_deadline(
                root.clone(),
                &[
                    "/usr/bin/test".into(),
                    "-x".into(),
                    executable.to_string_lossy().into(),
                ],
                receiver,
                Some(environment.clone()),
                qualification_deadline.unwrap_or(VERIFICATION_DEADLINE),
            )
            .await?;
            if probe["observation"]["failure"] == "native_verification_sandbox_unavailable" {
                return Err(CoreError::Refused(
                    "native_verification_sandbox_unavailable",
                ));
            }
            let executable_confirmed =
                probe["observation"]["complete"] == true && probe["observation"]["exit_code"] == 0;
            if executable_confirmed
                && (qualification_deadline.is_none() || clean_verifier_receipt(&probe, ""))
            {
                available = true;
                break;
            }
        }
        if !available {
            return Err(CoreError::Refused("verification_executable_unavailable"));
        }
    }
    Ok(())
}
fn clean_verifier_receipt(receipt: &Value, stdout: &str) -> bool {
    let observed = &receipt["observation"];
    receipt["profile"] == "native-readonly-landlock"
        && observed["complete"] == true
        && observed["output_truncated"] == false
        && observed.get("failure") == Some(&Value::Null)
        && observed["exit_code"] == 0
        && observed["stdout"] == stdout
        && observed["stderr"] == ""
}

/// Both the host control and extracted Dev startup use the real planning and
/// verification paths, including the service's native environment and Landlock.
pub(crate) async fn qualification_verifier(root: PathBuf) -> CoreResult<String> {
    const DEADLINE: Duration = Duration::from_secs(10);
    let argv = ["/usr/bin/cat".to_owned(), "file".to_owned()];
    verification_preflight_checks(
        root.clone(),
        &json!([argv]),
        crate::tool_path::environment(),
        Some(DEADLINE),
    )
    .await?;
    let (_cancel, receiver) = tokio::sync::watch::channel(false);
    let receipt = verify_with_deadline(root, &argv, receiver, None, DEADLINE).await?;
    if !clean_verifier_receipt(&receipt, "confirmed") {
        return Err(CoreError::Refused("qualification_verifier_incomplete"));
    }
    receipt["tool_call_ref"]
        .as_str()
        .map(str::to_owned)
        .ok_or(CoreError::Refused("qualification_verifier_incomplete"))
}

pub(super) async fn git_ref(root: &Path, args: &[&str]) -> CoreResult<Output> {
    let mut argv = vec![
        "/usr/bin/git".into(),
        "-c".into(),
        "core.fsmonitor=false".into(),
    ];
    argv.extend(args.iter().map(|s| s.to_string()));
    let (_cancel, receiver) = tokio::sync::watch::channel(false);
    let result = capture(command(root, &argv), Duration::from_secs(10), receiver).await?;
    if !result.complete || !matches!(result.code, Some(0 | 1)) {
        return Err(CoreError::Refused("project_revision_unavailable"));
    }
    Ok(result)
}
struct CheckoutHead {
    commit: Option<String>,
    /// Preserve the project digest input, including the symbolic ref when present.
    digest_input: Vec<u8>,
}
impl CheckoutHead {
    fn branch(&self) -> Option<&str> {
        self.digest_input
            .splitn(2, |b| *b == 0)
            .nth(1)
            .and_then(|s| std::str::from_utf8(s).ok())
            .and_then(|s| s.trim_end_matches('\n').strip_prefix("refs/heads/"))
    }
}
async fn git_head(root: &Path) -> CoreResult<CheckoutHead> {
    let head = git_ref(root, &["rev-parse", "--verify", "--quiet", "HEAD"]).await?;
    let symbolic = git_ref(root, &["symbolic-ref", "--quiet", "HEAD"]).await?;
    if head.code == Some(1) {
        if symbolic.code != Some(0) {
            return Err(refused());
        }
        let branch = std::str::from_utf8(&symbolic.stdout)
            .map_err(|_| refused())?
            .trim_end_matches('\n');
        if !branch.starts_with("refs/") || branch.len() > 1024 {
            return Err(refused());
        }
        let missing = git_ref(root, &["show-ref", "--verify", "--quiet", branch]).await?;
        if missing.code != Some(1) {
            return Err(refused());
        }
    }
    let commit = if head.code == Some(0) {
        let oid = std::str::from_utf8(&head.stdout)
            .map_err(|_| refused())?
            .trim_end_matches('\n');
        if !matches!(oid.len(), 40 | 64) || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(refused());
        }
        Some(oid.to_owned())
    } else {
        None
    };
    let mut digest_input = head.stdout;
    digest_input.push(0);
    digest_input.extend(symbolic.stdout);
    Ok(CheckoutHead {
        commit,
        digest_input,
    })
}

/// Git recognizes its empty tree even when it has never been written to the
/// object database. Compute its ID in the checkout's own object format.
pub(super) async fn unborn_diff_base(root: &Path) -> CoreResult<Option<String>> {
    if git_ref(root, &["rev-parse", "--verify", "--quiet", "HEAD"])
        .await?
        .code
        == Some(0)
    {
        return Ok(None);
    }
    if git_head(root).await?.commit.is_some() {
        return Ok(None);
    }
    let tree = git_ref(root, &["hash-object", "-t", "tree", "--stdin"]).await?;
    let oid = std::str::from_utf8(&tree.stdout)
        .map_err(|_| refused())?
        .trim_end_matches('\n');
    if tree.code != Some(0)
        || !matches!(oid.len(), 40 | 64)
        || !oid.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(refused());
    }
    Ok(Some(oid.to_owned()))
}
/// How completely one observation covers the project. A waiver of review is never
/// granted while any entry stands in by metadata only or the observation is incomplete.
#[derive(Default, Clone, Copy)]
struct Flags {
    metadata_only: bool,
    cap_reached: bool,
    incomplete: bool,
}
impl Flags {
    fn merge(&mut self, other: Flags) {
        self.metadata_only |= other.metadata_only;
        self.cap_reached |= other.cap_reached;
        self.incomplete |= other.incomplete;
    }
}
struct Observed {
    digest: String,
    head: Option<String>,
    branch: Option<String>,
    index_digest: Option<String>,
    ignored: Option<String>,
    flags: Flags,
    /// Per-file identity of the top-level checkout (only when asked for): a content
    /// hash per file, `dir:<commit>:<nested digest>` per nested checkout, and `empty/`
    /// per empty directory.
    manifest: std::collections::BTreeMap<String, String>,
    /// Raw content hashes for regular files fully read in this observation.
    raw_manifest: std::collections::BTreeMap<String, String>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum ManifestMode {
    None,
    Identity,
    Review,
    ReviewWithIndex,
    Commit,
}

/// An exact working-tree witness for the owner Git commit path, not a verification
/// digest. The ordinary checkout digest remains sensitive to HEAD and the index.
pub(super) struct CommitObservation {
    pub digest: String,
    pub content: String,
    pub head: String,
    pub branch: String,
    pub entries: std::collections::BTreeMap<String, String>,
}

pub(super) async fn observe_commit(root: PathBuf) -> Option<CommitObservation> {
    let listing = git_listing(&root, false).await.ok()?;
    // A detached or unborn checkout cannot yield a commit witness. The
    // caller still performs its required independent project digest.
    listing.head.commit.as_ref()?;
    listing.head.branch()?;
    let o = observe_listed(root, 0, ManifestMode::Commit, false, listing)
        .await
        .ok()?;
    if o.flags.incomplete || o.flags.metadata_only || o.flags.cap_reached {
        return None;
    }
    let mut h = <sha2::Sha256 as sha2::Digest>::new();
    for (path, identity) in o.manifest {
        feed(&mut h, path.as_bytes());
        feed(&mut h, identity.as_bytes());
    }
    Some(CommitObservation {
        digest: o.digest,
        content: hex(h),
        head: o.head?,
        branch: o.branch?,
        entries: o.raw_manifest,
    })
}
const NESTED_DEPTH: u8 = 4;
pub(super) async fn observe(root: PathBuf) -> CoreResult<EvidenceSnapshot> {
    Ok(observe_with(root, ManifestMode::None).await?.0)
}
#[cfg(test)]
tokio::task_local! {
    pub(super) static DIGEST_OBSERVATION_FAILURE: &'static str;
    pub(super) static MANIFEST_OBSERVATIONS: std::cell::Cell<usize>;
}
// Key this fixture limit by disposable checkout so a resumed native driver on
// another Tokio task sees the same filesystem limit as the original driver.
#[cfg(test)]
static PLAIN_WALK_LIMITS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::BTreeMap<PathBuf, usize>>,
> = std::sync::LazyLock::new(Default::default);
#[cfg(test)]
pub(super) struct PlainWalkLimit(PathBuf);
#[cfg(test)]
impl PlainWalkLimit {
    pub(super) fn set(root: &Path, limit: usize) -> Self {
        let prior = PLAIN_WALK_LIMITS
            .lock()
            .unwrap()
            .insert(root.to_owned(), limit);
        assert!(prior.is_none());
        Self(root.to_owned())
    }
}
#[cfg(test)]
impl Drop for PlainWalkLimit {
    fn drop(&mut self) {
        PLAIN_WALK_LIMITS.lock().unwrap().remove(&self.0);
    }
}
/// `observe`'s project digest alone, for presentation reads that compare a result with
/// the folder. Ignored files feed only the ignored digest and completeness flags, so
/// this pass never lists or visits them (a dependency folder can hold most of a
/// project's files); the digest is the one `observe` returns for the same folder.
pub(super) async fn observe_digest(root: PathBuf) -> CoreResult<String> {
    #[cfg(test)]
    if let Ok(code) = DIGEST_OBSERVATION_FAILURE.try_with(|code| *code) {
        return Err(CoreError::Refused(code));
    }
    Ok(observe_checkout(root, 0, ManifestMode::None, false)
        .await?
        .digest)
}
/// A fresh, complete digest for a result-bound owner action.
pub(super) async fn observe_result_checkout(root: PathBuf) -> CoreResult<(String, Option<String>)> {
    let observed = observe_checkout(root, 0, ManifestMode::None, false).await?;
    if observed.flags.incomplete || observed.flags.cap_reached || observed.flags.metadata_only {
        return Err(CoreError::Refused("stale_result"));
    }
    Ok((observed.digest, observed.head))
}

pub(super) async fn observe_audit_checkout(
    root: PathBuf,
) -> CoreResult<(String, usize, Vec<String>)> {
    let observed = observe_checkout(root, 0, ManifestMode::Identity, false).await?;
    if observed.flags.incomplete || observed.flags.cap_reached || observed.flags.metadata_only {
        return Err(CoreError::Refused("current_scope_unobservable"));
    }
    let count = observed.manifest.len();
    let paths = observed
        .manifest
        .into_keys()
        .take(24)
        .scan(4096usize, |remaining, path| {
            let size = serde_json::to_vec(&path).ok()?.len();
            *remaining = remaining.checked_sub(size)?;
            Some(path)
        })
        .collect();
    Ok((observed.digest, count, paths))
}

/// Source file bytes from the same complete observation as the release digest.
/// Ignored files and credentials outside the checkout are not build inputs.
pub(super) async fn observe_release_inputs(
    root: PathBuf,
) -> CoreResult<(String, std::collections::BTreeMap<String, String>)> {
    let observed = observe_checkout(root, 0, ManifestMode::Review, false).await?;
    if observed.flags.incomplete || observed.flags.cap_reached || observed.flags.metadata_only {
        return Err(CoreError::Refused("release_source_unavailable"));
    }
    Ok((observed.digest, observed.raw_manifest))
}

/// Observation plus the per-file manifest of the same pass, for change attribution.
/// The manifest is `None` when the observation is incomplete or stands in by metadata
/// only anywhere: a changed-file list built from it could not be trusted.
pub(super) async fn observe_manifest(
    root: PathBuf,
) -> CoreResult<(
    EvidenceSnapshot,
    Option<std::collections::BTreeMap<String, String>>,
)> {
    #[cfg(test)]
    let _ = MANIFEST_OBSERVATIONS.try_with(|count| count.set(count.get() + 1));
    let (snapshot, manifest, _, _) = observe_with(root, ManifestMode::Identity).await?;
    let usable = !(snapshot.incomplete || snapshot.metadata_only || snapshot.cap_reached);
    Ok((snapshot, usable.then_some(manifest)))
}
/// Observation used to prepare a reviewer packet. Raw SHA-256 values are
/// retained only for regular files whose complete bytes were read during the
/// same bounded observation.
pub(super) async fn observe_review_manifest(
    root: PathBuf,
) -> CoreResult<(
    EvidenceSnapshot,
    Option<std::collections::BTreeMap<String, String>>,
    std::collections::BTreeMap<String, String>,
)> {
    let (snapshot, manifest, raw, _) = observe_with(root, ManifestMode::Review).await?;
    let usable = !(snapshot.incomplete || snapshot.metadata_only || snapshot.cap_reached);
    Ok((snapshot, usable.then_some(manifest), raw))
}

/// Include the exact semantic index from the same observation. This lets a
/// private review compare staged state even when its branch ref is different.
pub(super) async fn observe_review_manifest_with_index(
    root: PathBuf,
) -> CoreResult<(
    EvidenceSnapshot,
    Option<std::collections::BTreeMap<String, String>>,
    std::collections::BTreeMap<String, String>,
    Option<String>,
)> {
    let (snapshot, manifest, raw, index) =
        observe_with(root, ManifestMode::ReviewWithIndex).await?;
    let usable = !(snapshot.incomplete || snapshot.metadata_only || snapshot.cap_reached);
    Ok((
        snapshot,
        usable.then_some(manifest),
        raw,
        index.filter(|_| usable),
    ))
}
async fn observe_with(
    root: PathBuf,
    with_manifest: ManifestMode,
) -> CoreResult<(
    EvidenceSnapshot,
    std::collections::BTreeMap<String, String>,
    std::collections::BTreeMap<String, String>,
    Option<String>,
)> {
    let o = observe_checkout(root, 0, with_manifest, true).await?;
    let manifest = o.manifest;
    let o = Observed {
        manifest: Default::default(),
        ..o
    };
    Ok((
        EvidenceSnapshot {
            project_digest: Some(o.digest),
            head: o.head,
            ignored_digest: o.ignored,
            metadata_only: o.flags.metadata_only,
            cap_reached: o.flags.cap_reached,
            incomplete: o.flags.incomplete,
            ..Default::default()
        },
        manifest,
        o.raw_manifest,
        o.index_digest,
    ))
}
type ObservedFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = CoreResult<Observed>> + Send>>;
fn observe_root(root: PathBuf, depth: u8, with_ignored: bool) -> ObservedFuture {
    Box::pin(observe_checkout(
        root,
        depth,
        ManifestMode::None,
        with_ignored,
    ))
}
/// What one observation pass hashes: Git's listing of a repository, or the plain walk
/// of a folder that is in no repository (`plain_listing`).
struct Listing {
    /// NUL-separated deliverable paths; a nested checkout is listed as `dir/`.
    paths: Vec<u8>,
    index: Vec<u8>,
    pruned: Option<BTreeSet<Vec<u8>>>,
    ignored: Option<Vec<u8>>,
    head: CheckoutHead,
}
async fn observe_checkout(
    root: PathBuf,
    depth: u8,
    with_manifest: ManifestMode,
    with_ignored: bool,
) -> CoreResult<Observed> {
    observe_checkout_with_git(root, depth, with_manifest, with_ignored, "/usr/bin/git").await
}

async fn observe_checkout_with_git(
    root: PathBuf,
    depth: u8,
    with_manifest: ManifestMode,
    with_ignored: bool,
    git_program: &str,
) -> CoreResult<Observed> {
    // A genuinely plain folder can be walked even without installed Git. Other
    // Git failures (e.g. an unreadable or untrusted repository) remain refusals.
    let git = if git_program_missing(git_program) {
        if !root.is_dir() || !no_checkout_marker(&root) {
            return Err(CoreError::Refused("project_revision_unavailable"));
        }
        None
    } else {
        match git_listing(&root, with_ignored).await {
            Ok(listing) => Some(listing),
            Err(e) if e.code() == "project_revision_unavailable" && no_repository(&root).await => {
                None
            }
            Err(e) => return Err(e),
        }
    };
    let listing = match git {
        Some(listing) => listing,
        None => {
            let r = root.clone();
            let limit = WALK_LIMIT;
            #[cfg(test)]
            let limit = PLAIN_WALK_LIMITS
                .lock()
                .unwrap()
                .get(&r)
                .copied()
                .unwrap_or(limit);
            tokio::task::spawn_blocking(move || plain_listing(&r, with_ignored, limit))
                .await
                .map_err(|_| refused())??
        }
    };
    observe_listed(root, depth, with_manifest, with_ignored, listing).await
}
/// Without Git's discovery, require positive evidence that no ancestor has a
/// checkout marker. Broken links, worktree pointer files and lookup errors are
/// not evidence of absence.
pub(crate) fn no_checkout_marker(root: &Path) -> bool {
    root.ancestors().all(|dir| {
        dir.join(".git")
            .symlink_metadata()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    })
}

fn git_program_missing(program: &str) -> bool {
    std::fs::metadata(program).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

/// Use Git's own discovery result, or check ancestors if the fixed executable
/// is absent. An installed but broken Git, timeout or lookup error is not enough.
pub(crate) async fn no_repository(root: &Path) -> bool {
    let git_program = "/usr/bin/git";
    if git_program_missing(git_program) {
        return root.is_dir() && no_checkout_marker(root);
    }
    if !matches!(std::fs::symlink_metadata(root.join(".git")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound)
    {
        return false;
    }
    let argv = [
        git_program.to_owned(),
        "-c".into(),
        "core.fsmonitor=false".into(),
        "rev-parse".into(),
        "--is-inside-work-tree".into(),
    ];
    let (_cancel, receiver) = tokio::sync::watch::channel(false);
    match capture(command(root, &argv), Duration::from_secs(10), receiver).await {
        Ok(o) => {
            o.complete
                && o.code == Some(128)
                && o.stdout.is_empty()
                && String::from_utf8_lossy(&o.stderr).contains("not a git repository")
        }
        Err(_) => false,
    }
}
/// The private stores and dev markers at the top of a project; never project content.
const PRIVATE_TOP: [&str; 5] = [
    ".cortex",
    ".cortex-dev",
    ".cortex-dev-owner.json",
    ".cortex-workspace-dev.json",
    // The runtime's per-project scratch (`cortex_core::project_tmp`): every command's
    // temporary files live here, so it is never project content.
    cortex_core::project_tmp::DIRECTORY,
];
/// The runtime scratch below the project folder `rel` names (empty: the folder itself).
fn is_project_scratch(rel: &[u8], name: &[u8]) -> bool {
    rel.is_empty() && name == cortex_core::project_tmp::DIRECTORY.as_bytes()
}
pub(crate) fn plain_listing_excludes(name: &[u8], top: bool, is_dir: bool) -> bool {
    (top && PRIVATE_TOP.iter().any(|t| t.as_bytes() == name))
        || (is_dir && matches!(name, b".cortex" | b".cortex-dev"))
}

/// The NUL-separated deliverable paths of a plain project folder (`plain_listing`),
/// for the per-command change record (`native_change_set`).
pub(crate) fn plain_paths(root: &Path) -> CoreResult<Vec<u8>> {
    Ok(plain_listing(root, false, WALK_LIMIT)?.paths)
}
/// The listing of a plain project folder, in no Git repository: every entry that is
/// not a directory (regular files, symlinks by their target, special files) is a
/// deliverable path, as Git lists an untracked one; a directory holding a `.git` entry
/// is a nested checkout listed as `dir/` and observed by its own pass; nothing is
/// ignored (no ignore rules apply without a repository), so the ignored listing is
/// empty. The private stores at the top and `.cortex`/`.cortex-dev` directories at any
/// depth are skipped, as the empty-directory walk skips them. An unreadable directory
/// is a refusal, never a partial listing; more than `WALK_LIMIT` entries is refused.
/// Order does not matter: the digest sorts the names.
fn plain_listing(root: &Path, with_ignored: bool, limit: usize) -> CoreResult<Listing> {
    use std::os::unix::ffi::OsStrExt;
    let mut paths = Vec::new();
    let mut seen = 0usize;
    let mut pending = vec![(root.to_owned(), Vec::<u8>::new())];
    while let Some((dir, rel)) = pending.pop() {
        for entry in std::fs::read_dir(&dir).map_err(|_| unreadable())? {
            let entry = entry.map_err(|_| unreadable())?;
            seen += 1;
            if seen > limit {
                return Err(CoreError::Refused("project_unobservable_too_many_paths"));
            }
            let name = entry.file_name();
            let name = name.as_bytes();
            let is_dir = entry.file_type().map_err(|_| unreadable())?.is_dir();
            if plain_listing_excludes(name, rel.is_empty(), is_dir) {
                continue;
            }
            let mut path = rel.clone();
            if !path.is_empty() {
                path.push(b'/');
            }
            path.extend_from_slice(name);
            if is_dir {
                if entry.path().join(".git").symlink_metadata().is_ok() {
                    path.push(b'/');
                    paths.extend_from_slice(&path);
                    paths.push(0);
                    continue;
                }
                pending.push((entry.path(), path));
            } else {
                paths.extend_from_slice(&path);
                paths.push(0);
            }
        }
    }
    Ok(Listing {
        paths,
        index: Vec::new(),
        pruned: None,
        ignored: with_ignored.then(Vec::new),
        head: CheckoutHead {
            commit: None,
            digest_input: b"plain-folder".to_vec(),
        },
    })
}
async fn git_listing(root: &Path, with_ignored: bool) -> CoreResult<Listing> {
    git_listing_with_ignored_limit(root, with_ignored.then_some(LISTING_OUTPUT)).await
}
async fn git_listing_with_ignored_limit(
    root: &Path,
    ignored_output_limit: Option<usize>,
) -> CoreResult<Listing> {
    let root = root.to_owned();
    const EXCLUDE: [&str; 5] = [
        ":(exclude).cortex",
        ":(exclude).cortex-dev",
        ":(exclude).cortex-dev-owner.json",
        ":(exclude).cortex-workspace-dev.json",
        ":(exclude).tmp",
    ];
    let pathspec = |base: &[&'static str]| -> Vec<&'static str> {
        let mut v = base.to_vec();
        v.extend(["--", "."]);
        v.extend(EXCLUDE);
        v
    };
    let paths = git(
        &root,
        &pathspec(&[
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ]),
    )
    .await?;
    let index = git(&root, &pathspec(&["ls-files", "--stage", "-z"])).await?;
    // The outermost wholly ignored directories (Git stops at each): the empty-directory
    // walk never descends into them, in every observation, so their digests agree.
    // A failed listing makes the folder unobservable; it never switches to another
    // walk rule, whose digest would differ for the same tree.
    let pruned: Option<BTreeSet<Vec<u8>>> = Some(
        git(
            &root,
            &pathspec(&[
                "ls-files",
                "--others",
                "--ignored",
                "--exclude-standard",
                "--directory",
                "-z",
            ]),
        )
        .await?
        .split(|c| *c == 0)
        .filter_map(|p| p.strip_suffix(b"/"))
        .filter(|p| !p.is_empty())
        .map(<[u8]>::to_vec)
        .collect(),
    );
    // Spend a separate listing budget on ignored metadata. An overflow here
    // must not discard the deliverable listing or supply a partial digest.
    // A digest-only observation never requests this listing.
    let ignored = if let Some(limit) = ignored_output_limit {
        git_with_limit(
            &root,
            &pathspec(&[
                "ls-files",
                "--others",
                "--ignored",
                "--exclude-standard",
                "-z",
            ]),
            limit,
        )
        .await
        .ok()
    } else {
        None
    };
    // Ref-only queries never invoke worktree clean/smudge filters or hooks.
    let head = git_head(&root).await?;
    Ok(Listing {
        paths,
        index,
        pruned,
        ignored,
        head,
    })
}
async fn observe_listed(
    root: PathBuf,
    depth: u8,
    with_manifest: ManifestMode,
    with_ignored: bool,
    listing: Listing,
) -> CoreResult<Observed> {
    let Listing {
        paths,
        index,
        pruned,
        ignored,
        head,
    } = listing;
    // Submodules and nested repositories: the commit their checkout is at plus the
    // digest of everything inside the checkout (tracked changes, untracked files,
    // empty directories, its own ignored files), observed the same way as the project.
    let mut heads = std::collections::BTreeMap::new();
    let mut flags = Flags::default();
    let mut nested_ignored: Vec<(String, Option<String>)> = Vec::new();
    let mut linked: Vec<String> = index
        .split(|c| *c == 0)
        .filter(|e| e.starts_with(b"160000 "))
        .filter_map(|e| e.splitn(2, |c| *c == b'\t').nth(1))
        .filter_map(|p| std::str::from_utf8(p).ok().map(str::to_owned))
        .collect();
    linked.extend(
        paths
            .split(|c| *c == 0)
            .filter(|p| p.ends_with(b"/"))
            .filter_map(|p| std::str::from_utf8(p).ok())
            .map(|p| p.trim_end_matches('/').to_owned()),
    );
    linked.sort();
    linked.dedup();
    for path in linked {
        let checkout = root.join(&path);
        let sane = !path.starts_with('/') && !path.split('/').any(|c| c == ".." || c == ".git");
        if !sane {
            return Err(CoreError::Refused("project_unobservable_path"));
        }
        // An uninitialised submodule is an empty directory; never ask the parent repository.
        if std::fs::symlink_metadata(checkout.join(".git")).is_err() {
            continue;
        }
        let r = git_ref(&checkout, &["rev-parse", "--verify", "--quiet", "HEAD"]).await?;
        let mut value = if r.code == Some(0) {
            String::from_utf8_lossy(&r.stdout).trim().to_owned()
        } else {
            "unborn".to_owned()
        };
        if depth >= NESTED_DEPTH {
            flags.incomplete = true;
            value.push_str(":unobserved-depth");
        } else {
            match observe_root(checkout, depth + 1, with_ignored).await {
                Ok(nested) => {
                    flags.merge(nested.flags);
                    value.push(':');
                    value.push_str(&nested.digest);
                    // Ignored files are not deliverable content: they feed the ignored digest.
                    nested_ignored.push((path.clone(), nested.ignored));
                }
                Err(e)
                    if matches!(
                        e.code(),
                        "project_revision_unavailable" | "project_unobservable_too_many_paths"
                    ) =>
                {
                    flags.incomplete = true;
                    value.push_str(":unobserved");
                }
                Err(e) => return Err(e),
            }
        }
        heads.insert(path, value);
    }
    let branch = head.branch().map(str::to_owned);
    let CheckoutHead {
        commit,
        digest_input,
    } = head;
    let for_commit = with_manifest == ManifestMode::Commit;
    let staged_review = with_manifest == ManifestMode::ReviewWithIndex && commit.is_some();
    let index_digest = staged_review.then(|| {
        use sha2::Digest;
        format!("{:x}", sha2::Sha256::digest(&index))
    });
    let git_oid_len = if for_commit {
        Some(commit.as_ref().ok_or_else(refused)?.len())
    } else {
        None
    };
    let witnessed_listing = (for_commit || staged_review).then(|| {
        (
            paths.clone(),
            index.clone(),
            pruned.clone(),
            digest_input.clone(),
        )
    });
    let observed_root = root.clone();
    let digest = tokio::task::spawn_blocking(move || {
        let mut manifest = std::collections::BTreeMap::new();
        let mut raw_manifest = std::collections::BTreeMap::new();
        let (d, f) = tree_collect_in(
            &root,
            &paths,
            &index,
            Some(&digest_input),
            &heads,
            (FILE_LIMIT, TOTAL_LIMIT, TIME_LIMIT),
            (with_manifest != ManifestMode::None).then_some(&mut manifest),
            matches!(
                with_manifest,
                ManifestMode::Review | ManifestMode::ReviewWithIndex | ManifestMode::Commit
            )
            .then_some(&mut raw_manifest),
            pruned.as_ref(),
            git_oid_len,
        )?;
        let i = ignored.and_then(|l| ignored_tree(&root, &l));
        Ok::<_, CoreError>((d, i, f, manifest, raw_manifest))
    })
    .await
    .map_err(|_| refused())??;
    // A commit or review witness cannot bridge a mixed HEAD/index observation. The standard
    // verifier's digest and its other observation modes stay byte-for-byte unchanged.
    if let Some((paths, index, pruned, head)) = witnessed_listing {
        let current = git_listing(&observed_root, false).await?;
        if paths != current.paths
            || index != current.index
            || pruned != current.pruned
            || head != current.head.digest_input
        {
            return Err(changed());
        }
    }
    let manifest = digest.3;
    let raw_manifest = digest.4;
    flags.merge(digest.2);
    // Ignored files are not deliverable content: an ignored digest that could not be
    // observed leaves it `None` (no review waiver can rest on it) but never makes the
    // deliverable observation, or its per-file manifest, incomplete.
    let mut ignored = digest.1;
    if !nested_ignored.is_empty() {
        use sha2::Digest;
        let mut h = sha2::Sha256::new();
        feed(
            &mut h,
            ignored.as_deref().unwrap_or("unobserved").as_bytes(),
        );
        for (path, nested) in &nested_ignored {
            feed(&mut h, path.as_bytes());
            feed(&mut h, nested.as_deref().unwrap_or("unobserved").as_bytes());
            if nested.is_none() {
                ignored = None;
            }
        }
        if ignored.is_some() {
            ignored = Some(hex(h));
        }
    }
    Ok(Observed {
        digest: digest.0,
        head: commit,
        branch,
        index_digest,
        ignored,
        flags,
        manifest,
        raw_manifest,
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use cortex_core::lifecycle::completion::restart_failure_record;

    #[test]
    fn cargo_observe_uses_private_target_without_a_checkout_grant() {
        assert!(cargo_target_private(true, false, false));
        assert!(cargo_target_private(false, false, false));
        assert!(cargo_target_private(false, true, true));
        assert!(!cargo_target_private(false, false, true));
    }

    #[test]
    fn cargo_target_preflight_covers_direct_and_wrapped_checks_only() {
        assert!(cargo_target_check(&[
            "cargo".into(),
            "test".into(),
            "--locked".into(),
            "--offline".into(),
            "-p".into(),
            "fixture".into(),
            "--lib".into()
        ]));
        assert!(cargo_target_check(&[
            "scripts/cortex-xtask.sh".into(),
            "test-fast".into()
        ]));
        assert!(cargo_target_check(&[
            "scripts/with-build-storage.sh".into(),
            "--worktree".into(),
            "~/.cargo/bin/cargo".into(),
            "test".into()
        ]));
        assert!(!cargo_target_check(&[
            "npm".into(),
            "run".into(),
            "verify".into()
        ]));
    }

    #[test]
    fn manifest_lists_content_hashes_nested_checkouts_and_empty_directories() {
        let base = std::env::temp_dir().join(format!("native-manifest-{}", std::process::id()));
        std::fs::create_dir_all(base.join("empty")).unwrap();
        std::fs::write(base.join("a"), "one").unwrap();
        std::fs::write(base.join("b"), "two").unwrap();
        let heads = [("sub".to_owned(), "abc:nested".to_owned())].into();
        let manifest = |paths: &[u8]| {
            let mut m = std::collections::BTreeMap::new();
            tree_collect(
                &base,
                paths,
                b"",
                None,
                &heads,
                (u64::MAX, u64::MAX, Duration::from_secs(60)),
                Some(&mut m),
            )
            .unwrap();
            m
        };
        let before = manifest(b"a\0b\0");
        assert_eq!(before.len(), 3, "{before:?}");
        assert!(before.contains_key("empty/"));
        std::fs::write(base.join("a"), "changed").unwrap();
        let after = manifest(b"a\0b\0");
        assert_ne!(before["a"], after["a"]);
        assert_eq!(before["b"], after["b"]);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn review_manifest_records_raw_sha256_for_fully_read_files() {
        let base = std::env::temp_dir().join(format!("native-raw-manifest-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("one"), b"one").unwrap();
        let heads = std::collections::BTreeMap::new();
        let mut identity = std::collections::BTreeMap::new();
        let mut raw = std::collections::BTreeMap::new();
        tree_collect_in(
            &base,
            b"one\0",
            b"",
            None,
            &heads,
            (u64::MAX, u64::MAX, Duration::from_secs(60)),
            Some(&mut identity),
            Some(&mut raw),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            raw.get("one").map(String::as_str),
            Some("7692c3ad3540bb803c020b3aee66cd8887123234ea0c6e7143c0add73ff431ed")
        );
        std::fs::remove_dir_all(&base).unwrap();
    }
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let p = std::env::temp_dir().join(format!(
                "native-effects-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            std::fs::create_dir(&p).unwrap();
            std::fs::write(p.join("file"), "confirmed").unwrap();
            std::fs::create_dir(p.join(".cortex-dev")).unwrap();
            std::fs::write(p.join(".cortex-dev/private"), "fixture-private").unwrap();
            Self(p)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }
    async fn sandbox_available(root: &Path) -> bool {
        let available = match verify(root.to_owned(), &["/bin/true".into()]).await {
            Err(e) => {
                assert_eq!(e.code(), "native_verification_sandbox_unavailable");
                false
            }
            Ok(r) if r["observation"]["failure"] == "native_verification_sandbox_unavailable" => {
                assert_eq!(r["observation"]["complete"], false);
                assert!(r["observation"]["exit_code"].is_null());
                false
            }
            Ok(r) => {
                assert_eq!(r["observation"]["complete"], true);
                assert_eq!(r["observation"]["exit_code"], 0);
                true
            }
        };
        if !available {
            assert!(
                std::env::var_os("CORTEX_REQUIRE_NAMESPACE_FIXTURES").is_none(),
                "verifier namespace required but unavailable"
            );
            eprintln!("verifier namespace unavailable: prelaunch refusal only");
        }
        available
    }
    fn git_cmd(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=F",
                "-c",
                "user.email=f@example.invalid",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "protocol.file.allow=always",
            ])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }
    /// The runtime's per-project scratch (`.tmp` at the project top) is never project
    /// content: creating it and everything a command leaves in it changes no digest,
    /// manifest or ignored digest, whether or not Git already ignores it; a nested `.tmp`
    /// stays project content, and an empty scratch is not an empty project directory.
    #[tokio::test]
    async fn the_project_scratch_is_never_project_content() {
        let f = Fixture::new();
        // A plain folder (no repository).
        let plain = f.0.join("plain");
        std::fs::create_dir_all(plain.join("src")).unwrap();
        std::fs::write(plain.join("src/a.rs"), "fn a() {}").unwrap();
        let d0 = observe_digest(plain.clone()).await.unwrap();
        let scratch = cortex_core::project_tmp::scratch(&plain, "command").unwrap();
        std::fs::create_dir_all(scratch.join("target/debug")).unwrap();
        std::fs::write(scratch.join("target/debug/out"), "build").unwrap();
        assert_eq!(observe_digest(plain.clone()).await.unwrap(), d0);
        let (snapshot, manifest) = observe_manifest(plain.clone()).await.unwrap();
        assert_eq!(snapshot.project_digest.as_deref(), Some(d0.as_str()));
        assert_eq!(manifest.unwrap().keys().collect::<Vec<_>>(), ["src/a.rs"]);
        assert!(plain_paths(&plain)
            .unwrap()
            .windows(4)
            .all(|w| w != b".tmp"));
        // A nested `.tmp` is ordinary project content.
        std::fs::create_dir_all(plain.join("web/.tmp")).unwrap();
        std::fs::write(plain.join("web/.tmp/note"), "kept").unwrap();
        assert_ne!(observe_digest(plain.clone()).await.unwrap(), d0);

        // A Git repository, with the local ignore rule and without it (an unwritable
        // exclude file), including the ignored-files digest and the empty-directory walk.
        let repo = f.0.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_cmd(&repo, &["init", "-q"]);
        std::fs::write(repo.join("tracked.txt"), "tracked").unwrap();
        git_cmd(&repo, &["add", "tracked.txt"]);
        git_cmd(&repo, &["commit", "-qm", "base"]);
        let before = observe(repo.clone()).await.unwrap();
        std::fs::create_dir(repo.join(".tmp")).unwrap();
        let empty_scratch = observe(repo.clone()).await.unwrap();
        assert_eq!(
            empty_scratch.project_digest, before.project_digest,
            "empty scratch"
        );
        let scratch = cortex_core::project_tmp::scratch(&repo, "command").unwrap();
        std::fs::write(scratch.join("file"), "x").unwrap();
        let ignored_locally = observe(repo.clone()).await.unwrap();
        assert_eq!(ignored_locally.project_digest, before.project_digest);
        assert_eq!(ignored_locally.ignored_digest, before.ignored_digest);
        // Without any ignore rule the exclusions still hide it.
        std::fs::write(repo.join(".git/info/exclude"), "").unwrap();
        std::fs::write(scratch.join("file"), "changed").unwrap();
        std::fs::create_dir_all(scratch.join("empty/dir")).unwrap();
        let unlisted = observe(repo.clone()).await.unwrap();
        assert_eq!(unlisted.project_digest, before.project_digest);
        assert_eq!(unlisted.ignored_digest, before.ignored_digest);
        assert!(!unlisted.incomplete);
    }

    #[tokio::test]
    async fn symlinks_submodules_large_and_ignored_files_are_observable_not_fatal() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let f = Fixture::new();
        let base = f.0.join("outer");
        let sub_source = f.0.join("sub-source");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::create_dir_all(&sub_source).unwrap();
        git_cmd(&sub_source, &["init", "-q"]);
        std::fs::write(sub_source.join("lib"), "lib").unwrap();
        git_cmd(&sub_source, &["add", "lib"]);
        git_cmd(&sub_source, &["commit", "-qm", "sub"]);
        git_cmd(&base, &["init", "-q"]);
        std::fs::write(base.join(".gitignore"), "ignored.log\n").unwrap();
        std::fs::write(base.join("real"), "real").unwrap();
        std::fs::create_dir(base.join("dir")).unwrap();
        std::fs::write(base.join("dir/inner"), "inner").unwrap();
        symlink("real", base.join("link-file")).unwrap();
        symlink("dir", base.join("link-dir")).unwrap();
        symlink("/nonexistent/target", base.join("dangling")).unwrap();
        std::fs::write(base.join("big"), vec![7u8; 17 * 1024 * 1024]).unwrap();
        std::fs::write(base.join("ignored.log"), "one").unwrap();
        git_cmd(&base, &["add", "."]);
        git_cmd(
            &base,
            &[
                "submodule",
                "add",
                "-q",
                sub_source.to_str().unwrap(),
                "sub",
            ],
        );
        git_cmd(&base, &["commit", "-qm", "base"]);
        let observe_both = || async {
            let e = observe(base.clone()).await.unwrap();
            (e.project_digest.unwrap(), e.ignored_digest.unwrap())
        };
        let (d0, i0) = observe_both().await;
        assert_eq!(observe_both().await, (d0.clone(), i0.clone()));
        // A retargeted link changes the digest; its target is never followed.
        symlink("elsewhere", base.join("untracked-link")).unwrap();
        let (d1, _) = observe_both().await;
        assert_ne!(d1, d0);
        std::fs::remove_file(base.join("untracked-link")).unwrap();
        std::fs::remove_file(base.join("link-file")).unwrap();
        symlink("dir/inner", base.join("link-file")).unwrap();
        let (d2, _) = observe_both().await;
        assert_ne!(d2, d0);
        // Content behind a symlinked directory is not part of the project listing and is not followed.
        std::fs::write(base.join("dir/inner"), "changed").unwrap();
        assert_ne!(observe_both().await.0, d2);
        std::fs::write(base.join("dir/inner"), "inner").unwrap();
        // A submodule checkout moving to a new commit is observed.
        let before = observe_both().await.0;
        std::fs::write(base.join("sub/new"), "x").unwrap();
        git_cmd(&base.join("sub"), &["add", "new"]);
        git_cmd(&base.join("sub"), &["commit", "-qm", "advance"]);
        assert_ne!(observe_both().await.0, before);
        // A large file is recorded by size/mtime with a marker: growth is seen.
        let before = observe_both().await.0;
        std::fs::write(base.join("big"), vec![7u8; 18 * 1024 * 1024]).unwrap();
        assert_ne!(observe_both().await.0, before);
        // Mode changes and ignored-file changes are seen (ignored ones in their own digest).
        // The baseline mode is fixed so the test does not depend on the ambient umask.
        std::fs::set_permissions(base.join("real"), std::fs::Permissions::from_mode(0o644))
            .unwrap();
        let (before, ignored_before) = observe_both().await;
        std::fs::set_permissions(base.join("real"), std::fs::Permissions::from_mode(0o600))
            .unwrap();
        assert_ne!(observe_both().await.0, before);
        std::fs::write(base.join("ignored.log"), "two!").unwrap();
        let (after, ignored_after) = observe_both().await;
        assert_ne!(ignored_after, ignored_before);
        assert_eq!(after, observe_both().await.0);
        // Unreadable content stays an explicit refusal.
        std::fs::set_permissions(base.join("real"), std::fs::Permissions::from_mode(0o000))
            .unwrap();
        if unsafe { libc::geteuid() } != 0 {
            let error = observe(base.clone()).await.err().unwrap();
            assert_eq!(error.code(), "project_unobservable_unreadable_content");
        }
        std::fs::set_permissions(base.join("real"), std::fs::Permissions::from_mode(0o600))
            .unwrap();
    }
    fn init_repo(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        git_cmd(dir, &["init", "-q"]);
        std::fs::write(dir.join("lib"), "lib").unwrap();
        git_cmd(dir, &["add", "lib"]);
        git_cmd(dir, &["commit", "-qm", "init"]);
    }

    #[tokio::test]
    async fn linked_commands_and_verifier_share_opt_in_compose_project_name() {
        let fixture = Fixture::new();
        let main = fixture.0.join("main");
        init_repo(&main);
        let first = fixture.0.join("first");
        let second = fixture.0.join("second");
        struct Worktrees<'a>(&'a Path, [&'a Path; 2]);
        impl Drop for Worktrees<'_> {
            fn drop(&mut self) {
                for root in self.1 {
                    if root.exists() {
                        git_cmd(self.0, &["worktree", "remove", root.to_str().unwrap()]);
                    }
                }
            }
        }
        let _worktrees = Worktrees(&main, [&first, &second]);
        for root in [&first, &second] {
            git_cmd(
                &main,
                &[
                    "worktree",
                    "add",
                    "--detach",
                    root.to_str().unwrap(),
                    "HEAD",
                ],
            );
            std::fs::create_dir(root.join("subdir")).unwrap();
        }
        let argv = [
            "/bin/sh",
            "-ec",
            "printf '%s' \"${CORTEX_COMPOSE_PROJECT_NAME-unset}\"",
        ]
        .map(str::to_owned);
        let main_receipt = verify(main.clone(), &argv).await.unwrap();
        assert_eq!(
            main_receipt["observation"]["exit_code"], 0,
            "{main_receipt}"
        );
        assert_eq!(main_receipt["observation"]["stdout"], "unset");
        let mut names = Vec::new();
        for root in [&first, &second] {
            let sandbox =
                crate::native_command_sandbox::Sandbox::prepare_worktree(root, &main, &[]).unwrap();
            let local = sandbox
                .command_at(&argv, Some(&root.join("subdir")))
                .unwrap()
                .output()
                .unwrap();
            assert!(local.status.success());
            let (_stop, cancel) = tokio::sync::watch::channel(false);
            let receipt = verify_worktree(root.to_path_buf(), main.clone(), &argv, cancel)
                .await
                .unwrap();
            assert_eq!(receipt["observation"]["exit_code"], 0, "{receipt}");
            let name = String::from_utf8(local.stdout).unwrap();
            assert_eq!(receipt["observation"]["stdout"], name);
            let suffix = name.strip_prefix("cortex-").unwrap();
            assert_eq!(suffix.len(), 32);
            assert!(suffix
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')));
            names.push(name);
        }
        assert_ne!(names[0], names[1]);
        let mut outside = std::process::Command::new("/bin/true");
        outside.env("COMPOSE_PROJECT_NAME", "owner-specified");
        crate::native_command_sandbox::set_compose_scope(&mut outside, Some(&first));
        let environment = outside
            .get_envs()
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(
            environment[std::ffi::OsStr::new("CORTEX_COMPOSE_PROJECT_NAME")].unwrap(),
            names[0].as_str()
        );
        assert_eq!(
            environment[std::ffi::OsStr::new("COMPOSE_PROJECT_NAME")].unwrap(),
            "owner-specified"
        );
    }
    #[tokio::test]
    async fn snapshot_reports_the_checkout_head_but_not_an_unborn_head() {
        let f = Fixture::new();
        let base = f.0.join("project");
        std::fs::create_dir(&base).unwrap();
        assert!(observe(base.clone()).await.unwrap().head.is_none());
        git_cmd(&base, &["init", "-q"]);
        assert!(observe(base.clone()).await.unwrap().head.is_none());
        git_cmd(&base, &["commit", "--allow-empty", "-qm", "initial"]);
        let output = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&base)
            .output()
            .unwrap();
        assert!(output.status.success());
        let expected = std::str::from_utf8(&output.stdout).unwrap().trim_end();
        assert_eq!(
            observe(base.clone()).await.unwrap().head.as_deref(),
            Some(expected)
        );
        git_cmd(&base, &["checkout", "--quiet", "--detach", expected]);
        assert_eq!(observe(base).await.unwrap().head.as_deref(), Some(expected));
    }

    /// A project whose ignored files list to far more than the general 1 MiB command
    /// output bound is observed completely: a usable manifest and an ignored digest
    /// that moves with ignored changes while the project digest stays.
    #[tokio::test]
    async fn a_large_ignored_listing_is_observed_completely() {
        let f = Fixture::new();
        let base = f.0.join("project");
        init_repo(&base);
        std::fs::write(base.join(".gitignore"), "out/\n").unwrap();
        git_cmd(&base, &["add", ".gitignore"]);
        git_cmd(&base, &["commit", "-qm", "ignore"]);
        let long = "n".repeat(100);
        for d in 0..12 {
            let dir = base.join(format!("out/d{d}"));
            std::fs::create_dir_all(&dir).unwrap();
            for i in 0..1000 {
                std::fs::write(dir.join(format!("{long}{i}")), "x").unwrap();
            }
        }
        let listing = git_listing(&base, true).await.unwrap();
        assert!(
            listing.ignored.as_ref().unwrap().len() > OUTPUT,
            "the fixture must exceed the general output bound"
        );
        let (snapshot, manifest) = observe_manifest(base.clone()).await.unwrap();
        assert!(!snapshot.incomplete && !snapshot.metadata_only && !snapshot.cap_reached);
        let i0 = snapshot.ignored_digest.clone().expect("ignored digest");
        let d0 = snapshot.project_digest.clone().unwrap();
        let manifest = manifest.expect("a complete observation has a manifest");
        assert!(manifest.keys().all(|k| !k.starts_with("out/")));
        std::fs::write(base.join(format!("out/d3/{long}7")), "changed").unwrap();
        let (after, again) = observe_manifest(base.clone()).await.unwrap();
        assert!(!after.incomplete && again.is_some());
        assert_eq!(after.project_digest.unwrap(), d0);
        assert_ne!(after.ignored_digest.unwrap(), i0);

        // Set the independent ignored listing limit below the fixture size to
        // exercise actual output truncation without requiring a 256 MiB fixture.
        let listing = git_listing_with_ignored_limit(&base, Some(OUTPUT))
            .await
            .unwrap();
        assert!(listing.ignored.is_none());
        let observed = observe_listed(base, 0, ManifestMode::Review, true, listing)
            .await
            .unwrap();
        assert!(observed.ignored.is_none());
        assert!(!observed.flags.incomplete);
        assert!(!observed.flags.cap_reached);
        assert!(!observed.flags.metadata_only);
        assert_eq!(observed.digest, d0);
        assert_eq!(observed.manifest, manifest);
        assert_eq!(
            observed.raw_manifest.keys().collect::<Vec<_>>(),
            [".gitignore", "lib"]
        );
    }

    #[tokio::test]
    async fn deliverable_content_over_the_file_limit_has_no_usable_manifest() {
        let f = Fixture::new();
        let base = f.0.join("project");
        init_repo(&base);
        // Sparse, so this exercises the real production cap without allocating
        // or hashing GiB of fixture data.
        File::create(base.join("large"))
            .unwrap()
            .set_len(FILE_LIMIT + 1)
            .unwrap();
        let (snapshot, manifest) = observe_manifest(base).await.unwrap();
        assert!(snapshot.cap_reached && snapshot.incomplete && snapshot.metadata_only);
        assert!(manifest.is_none());
    }

    /// The ignored digest ignores listing order and private stores, but records a
    /// listed entry that vanished before the metadata pass.
    #[test]
    fn ignored_digest_is_order_free_and_survives_vanished_entries() {
        let f = Fixture::new();
        std::fs::create_dir_all(f.0.join("out")).unwrap();
        std::fs::write(f.0.join("out/a"), "a").unwrap();
        std::fs::write(f.0.join("out/b"), "b").unwrap();
        let sorted = ignored_tree(&f.0, b"out/a\0out/b\0").unwrap();
        assert_eq!(
            ignored_tree(&f.0, b"out/b\0out/a\0out/b\0").unwrap(),
            sorted
        );
        assert_eq!(
            ignored_tree(&f.0, b"out/a\0out/b\0sub/.cortex/x\0").unwrap(),
            sorted
        );
        let vanished = ignored_tree(&f.0, b"out/a\0out/b\0out/gone\0").unwrap();
        assert_ne!(vanished, sorted);
        assert!(ignored_tree(&f.0, b"../escape\0").is_none());
        assert!(ignored_tree_within(&f.0, b"out/a\0", Duration::ZERO).is_none());
    }

    #[test]
    fn ignored_digest_is_unobserved_across_changes_to_an_unreadable_entry() {
        use std::os::unix::fs::PermissionsExt;
        let f = Fixture::new();
        let closed = f.0.join("out/closed");
        std::fs::create_dir_all(&closed).unwrap();
        let entry = File::create(closed.join("c")).unwrap();
        let listing = b"out/closed/c\0";
        let readable = ignored_tree(&f.0, listing).unwrap();

        // Keep a descriptor so the entry can change without restoring traversal.
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).unwrap();
        let lookup_failed = lookup(&File::open(&f.0).unwrap(), "out/closed/c", false).is_err();
        let before = ignored_tree(&f.0, listing);
        entry.set_len(42).unwrap();
        let after = ignored_tree(&f.0, listing);
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o700)).unwrap();

        // A privileged test process may bypass the mode bits. The next test
        // exercises the error branch independently of permissions.
        if lookup_failed {
            assert!(before.is_none());
            assert!(after.is_none());
        }
        assert_ne!(ignored_tree(&f.0, listing).unwrap(), readable);
    }

    #[test]
    fn repeated_metadata_lookup_failure_never_yields_an_ignored_digest() {
        let f = Fixture::new();
        // Simulate a listing that cannot be resolved by a single metadata lookup.
        // Unlike chmod, this still triggers a lookup error when tests run as root.
        let name = "x".repeat(libc::PATH_MAX as usize);
        assert!(lookup(&File::open(&f.0).unwrap(), &name, false).is_err());
        assert!(ignored_tree(&f.0, name.as_bytes()).is_none());
        let unsorted = format!("z\0{name}\0");
        assert!(ignored_tree(&f.0, unsorted.as_bytes()).is_none());
    }

    #[tokio::test]
    async fn empty_directories_inside_ignored_trees_are_not_walked() {
        let f = Fixture::new();
        let base = f.0.join("project");
        init_repo(&base);
        std::fs::write(base.join(".gitignore"), "target/\n").unwrap();
        git_cmd(&base, &["add", ".gitignore"]);
        git_cmd(&base, &["commit", "-qm", "ignore"]);
        std::fs::create_dir_all(base.join("target/debug/deps")).unwrap();
        let full = observe(base.clone()).await.unwrap();
        let d0 = full.project_digest.clone().unwrap();
        assert!(!full.incomplete);
        assert_eq!(observe_digest(base.clone()).await.unwrap(), d0);
        // Build output under an ignored tree is not project content.
        std::fs::create_dir_all(base.join("target/debug/incremental/x")).unwrap();
        assert_eq!(observe_digest(base.clone()).await.unwrap(), d0);
        assert_eq!(
            observe(base.clone()).await.unwrap().project_digest.unwrap(),
            d0
        );
        // An empty directory elsewhere still is.
        std::fs::create_dir_all(base.join("docs/empty")).unwrap();
        let d1 = observe_digest(base.clone()).await.unwrap();
        assert_ne!(d1, d0);
        assert_eq!(
            observe(base.clone()).await.unwrap().project_digest.unwrap(),
            d1
        );
    }
    /// A plain project folder (in no Git repository) is observed completely by a walk:
    /// stable, blind to the private stores, moved by every write, delete, mode change and
    /// empty directory, with a usable per-file manifest and an (empty) ignored digest.
    #[tokio::test]
    async fn a_plain_folder_without_git_is_observed_by_a_walk() {
        use std::os::unix::fs::PermissionsExt;
        let f = Fixture::new();
        let base = f.0.join("plain");
        std::fs::create_dir(&base).unwrap();
        assert!(
            no_repository(&base).await,
            "the fixture must be in no repository"
        );
        // An empty folder is observable and complete.
        let empty = observe(base.clone()).await.unwrap();
        assert!(!empty.incomplete && !empty.metadata_only && !empty.cap_reached);
        assert!(empty.ignored_digest.is_some());
        let d_empty = empty.project_digest.unwrap();
        assert_eq!(observe_digest(base.clone()).await.unwrap(), d_empty);
        std::fs::create_dir_all(base.join("docs/notes")).unwrap();
        std::fs::write(base.join("docs/notes/a.md"), "one").unwrap();
        std::fs::write(base.join("top.txt"), "top").unwrap();
        // The baseline mode is fixed so the test does not depend on the ambient umask.
        std::fs::set_permissions(base.join("top.txt"), std::fs::Permissions::from_mode(0o644))
            .unwrap();
        std::os::unix::fs::symlink("top.txt", base.join("link")).unwrap();
        let (snapshot, manifest) = observe_manifest(base.clone()).await.unwrap();
        assert!(!snapshot.incomplete && !snapshot.metadata_only && !snapshot.cap_reached);
        let d0 = snapshot.project_digest.clone().unwrap();
        assert_ne!(d0, d_empty);
        let manifest = manifest.expect("a complete plain observation has a manifest");
        assert_eq!(
            manifest.keys().collect::<Vec<_>>(),
            ["docs/notes/a.md", "link", "top.txt"]
        );
        // Deterministic, and the digest-only pass agrees with the full one.
        assert_eq!(
            observe(base.clone()).await.unwrap().project_digest.unwrap(),
            d0
        );
        assert_eq!(observe_digest(base.clone()).await.unwrap(), d0);
        // The private stores and dev markers are never project content.
        std::fs::create_dir_all(base.join(".cortex/t")).unwrap();
        std::fs::write(base.join(".cortex/t/pipeline.md"), "private").unwrap();
        std::fs::create_dir_all(base.join(".cortex-dev")).unwrap();
        std::fs::write(base.join(".cortex-dev/cortex.sqlite3"), "private").unwrap();
        std::fs::write(base.join(".cortex-dev-owner.json"), "{}").unwrap();
        std::fs::write(base.join(".cortex-workspace-dev.json"), "{}").unwrap();
        std::fs::create_dir_all(base.join("docs/.cortex")).unwrap();
        std::fs::write(base.join("docs/.cortex/x"), "nested store").unwrap();
        assert_eq!(observe_digest(base.clone()).await.unwrap(), d0);
        // A write, a new file, a mode change and a delete each move the digest; the
        // manifest attributes the change to exactly the file.
        std::fs::write(base.join("docs/notes/a.md"), "two").unwrap();
        let (after, changed) = observe_manifest(base.clone()).await.unwrap();
        let changed = changed.unwrap();
        assert_ne!(after.project_digest.clone().unwrap(), d0);
        assert_ne!(changed["docs/notes/a.md"], manifest["docs/notes/a.md"]);
        assert_eq!(changed["top.txt"], manifest["top.txt"]);
        std::fs::write(base.join("docs/notes/a.md"), "one").unwrap();
        assert_eq!(observe_digest(base.clone()).await.unwrap(), d0);
        std::fs::write(base.join("new.txt"), "new").unwrap();
        let (_, added) = observe_manifest(base.clone()).await.unwrap();
        assert!(added.unwrap().contains_key("new.txt"));
        std::fs::remove_file(base.join("new.txt")).unwrap();
        assert_eq!(observe_digest(base.clone()).await.unwrap(), d0);
        std::fs::set_permissions(base.join("top.txt"), std::fs::Permissions::from_mode(0o600))
            .unwrap();
        assert_ne!(observe_digest(base.clone()).await.unwrap(), d0);
        std::fs::remove_file(base.join("top.txt")).unwrap();
        let (_, deleted) = observe_manifest(base.clone()).await.unwrap();
        assert!(!deleted.unwrap().contains_key("top.txt"));
        std::fs::write(base.join("top.txt"), "top").unwrap();
        std::fs::set_permissions(base.join("top.txt"), std::fs::Permissions::from_mode(0o644))
            .unwrap();
        let d1 = observe_digest(base.clone()).await.unwrap();
        // An empty directory is a project change, as in a repository.
        std::fs::create_dir(base.join("hollow")).unwrap();
        assert_ne!(observe_digest(base.clone()).await.unwrap(), d1);
        std::fs::remove_dir(base.join("hollow")).unwrap();
        assert_eq!(observe_digest(base.clone()).await.unwrap(), d1);
        // A nested repository inside the plain folder is observed by its own pass.
        init_repo(&base.join("nested"));
        let with_nested = observe(base.clone()).await.unwrap();
        assert!(!with_nested.incomplete);
        let d2 = with_nested.project_digest.unwrap();
        assert_ne!(d2, d1);
        std::fs::write(base.join("nested/lib"), "edited").unwrap();
        assert_ne!(observe_digest(base.clone()).await.unwrap(), d2);
        std::fs::write(base.join("nested/lib"), "lib").unwrap();
        assert_eq!(observe_digest(base.clone()).await.unwrap(), d2);
        // An unreadable directory is a refusal, never a partial listing.
        if unsafe { libc::geteuid() } != 0 {
            std::fs::create_dir(base.join("closed")).unwrap();
            std::fs::set_permissions(base.join("closed"), std::fs::Permissions::from_mode(0o000))
                .unwrap();
            let error = observe(base.clone()).await.err().unwrap();
            assert_eq!(error.code(), "project_unobservable_unreadable_content");
            std::fs::set_permissions(base.join("closed"), std::fs::Permissions::from_mode(0o700))
                .unwrap();
        }
    }
    #[tokio::test]
    async fn plain_folder_digest_with_git_executable_absent() {
        let base = std::env::temp_dir().join(format!("cw-no-git-{}", identity().unwrap()));
        std::fs::create_dir(&base).unwrap();
        let missing = base.join("missing-git");
        let observe = || {
            observe_checkout_with_git(
                base.clone(),
                0,
                ManifestMode::None,
                false,
                missing.to_str().unwrap(),
            )
        };
        std::fs::write(base.join("file"), "one").unwrap();
        let first = observe().await.unwrap().digest;
        assert_eq!(observe().await.unwrap().digest, first);
        std::fs::write(base.join("file"), "two").unwrap();
        assert_ne!(observe().await.unwrap().digest, first);

        std::os::unix::fs::symlink("missing", base.join(".git")).unwrap();
        assert_eq!(
            observe().await.err().unwrap().code(),
            "project_revision_unavailable"
        );
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// A broken repository (a `.git` entry Git cannot use) stays a refusal and is
    /// never observed as a plain folder.
    #[tokio::test]
    async fn a_broken_repository_is_refused_not_walked() {
        let f = Fixture::new();
        let base = f.0.join("broken");
        std::fs::create_dir(&base).unwrap();
        std::fs::write(base.join("file"), "x").unwrap();
        std::fs::write(base.join(".git"), "gitdir: /nonexistent/cortex-fixture\n").unwrap();
        assert!(!no_repository(&base).await);
        assert_eq!(
            observe(base.clone()).await.err().unwrap().code(),
            "project_revision_unavailable"
        );
        assert_eq!(
            observe_digest(base).await.err().unwrap().code(),
            "project_revision_unavailable"
        );
    }
    /// A repository is observed by Git exactly as before: its digest differs from the
    /// same files in a plain folder, which never stand in for a repository's.
    #[tokio::test]
    async fn a_repository_and_the_same_plain_files_have_different_digests() {
        let f = Fixture::new();
        let repo = f.0.join("repo");
        let plain = f.0.join("plain");
        init_repo(&repo);
        std::fs::create_dir(&plain).unwrap();
        std::fs::write(plain.join("lib"), "lib").unwrap();
        assert!(!no_repository(&repo).await);
        assert_ne!(
            observe_digest(repo).await.unwrap(),
            observe_digest(plain).await.unwrap()
        );
    }

    #[tokio::test]
    async fn review_index_witness_detects_staging_without_a_working_file_change() {
        let fixture = Fixture::new();
        let root = fixture.0.join("repo");
        init_repo(&root);
        std::fs::write(root.join("lib"), "working bytes").unwrap();
        let (before, files, raw, index) = observe_review_manifest_with_index(root.clone())
            .await
            .unwrap();
        git_cmd(&root, &["add", "lib"]);
        let (after, after_files, after_raw, after_index) =
            observe_review_manifest_with_index(root).await.unwrap();
        assert_eq!(files, after_files);
        assert_eq!(raw, after_raw);
        assert_eq!(before.head, after.head);
        assert_ne!(before.project_digest, after.project_digest);
        assert!(index.is_some() && after_index.is_some());
        assert_ne!(index, after_index);
    }
    #[tokio::test]
    async fn nested_dirty_state_empty_directories_and_metadata_only_are_observed() {
        let f = Fixture::new();
        let base = f.0.join("outer");
        let sub_source = f.0.join("sub-source");
        init_repo(&sub_source);
        init_repo(&base);
        git_cmd(
            &base,
            &[
                "submodule",
                "add",
                "-q",
                sub_source.to_str().unwrap(),
                "sub",
            ],
        );
        git_cmd(&base, &["commit", "-qm", "sub"]);
        // An untracked nested repository.
        init_repo(&base.join("nested"));
        let snap = || async { observe(base.clone()).await.unwrap() };
        let clean = snap().await;
        assert!(!clean.metadata_only && !clean.incomplete && !clean.cap_reached);
        let d0 = clean.project_digest.clone().unwrap();
        // Dirty tracked file inside the submodule (HEAD unchanged), then a second
        // different edit that leaves the same porcelain status.
        std::fs::write(base.join("sub/lib"), "dirty one").unwrap();
        let d1 = snap().await.project_digest.unwrap();
        assert_ne!(d1, d0);
        std::fs::write(base.join("sub/lib"), "dirty two").unwrap();
        let d2 = snap().await.project_digest.unwrap();
        assert_ne!(d2, d1);
        std::fs::write(base.join("sub/lib"), "lib").unwrap();
        assert_eq!(snap().await.project_digest.unwrap(), d0);
        // Untracked file and tracked edit in an untracked nested repository.
        std::fs::write(base.join("nested/extra"), "x").unwrap();
        let d3 = snap().await.project_digest.unwrap();
        assert_ne!(d3, d0);
        std::fs::remove_file(base.join("nested/extra")).unwrap();
        std::fs::write(base.join("nested/lib"), "edited").unwrap();
        assert_ne!(snap().await.project_digest.unwrap(), d0);
        std::fs::write(base.join("nested/lib"), "lib").unwrap();
        assert_eq!(snap().await.project_digest.unwrap(), d0);
        // Empty directory creation and removal, also inside a nested checkout.
        for dir in ["empty", "sub/hollow", "nested/hollow"] {
            std::fs::create_dir(base.join(dir)).unwrap();
            assert_ne!(snap().await.project_digest.unwrap(), d0, "{dir}");
            std::fs::remove_dir(base.join(dir)).unwrap();
            assert_eq!(snap().await.project_digest.unwrap(), d0, "{dir}");
        }
        // Ignored files are not deliverable: they never mark the observation metadata-only
        // or incomplete and never change the project digest; only the ignored digest moves.
        std::fs::write(base.join(".gitignore"), "ignored.log\ntarget/\n").unwrap();
        git_cmd(&base, &["add", ".gitignore"]);
        git_cmd(&base, &["commit", "-qm", "ignore"]);
        let d_ign = snap().await;
        let (pd, id0) = (
            d_ign.project_digest.clone().unwrap(),
            d_ign.ignored_digest.clone().unwrap(),
        );
        std::fs::create_dir(base.join("target")).unwrap();
        std::fs::write(base.join("target/out"), "build").unwrap();
        std::fs::write(base.join("ignored.log"), "one").unwrap();
        let with = snap().await;
        assert!(!with.metadata_only && !with.incomplete);
        assert_eq!(with.project_digest.clone().unwrap(), pd);
        let id1 = with.ignored_digest.clone().unwrap();
        assert_ne!(id1, id0);
        assert_eq!(
            snap().await.ignored_digest.unwrap(),
            id1,
            "unchanged ignored files are stable"
        );
        std::fs::write(base.join("target/out"), "changed!").unwrap();
        assert_ne!(snap().await.ignored_digest.unwrap(), id1);
        // An ignored file inside a nested checkout moves the ignored digest, not the project's.
        std::fs::remove_dir_all(base.join("target")).unwrap();
        std::fs::remove_file(base.join("ignored.log")).unwrap();
        assert_eq!(snap().await.ignored_digest.unwrap(), id0);
        std::fs::write(base.join("nested/.gitignore"), "cache\n").unwrap();
        git_cmd(&base.join("nested"), &["add", ".gitignore"]);
        git_cmd(&base.join("nested"), &["commit", "-qm", "ignore"]);
        let nd = snap().await;
        let (npd, nid) = (nd.project_digest.unwrap(), nd.ignored_digest.unwrap());
        std::fs::write(base.join("nested/cache"), "x").unwrap();
        let nd2 = snap().await;
        assert_eq!(nd2.project_digest.unwrap(), npd);
        assert_ne!(nd2.ignored_digest.unwrap(), nid);
        std::fs::remove_file(base.join("nested/cache")).unwrap();
        // Large tracked content is hashed in full: a same-size edit with the mtime
        // restored is still seen, and nothing is metadata-only.
        std::fs::write(base.join("big"), vec![1u8; 17 * 1024 * 1024]).unwrap();
        let before = snap().await;
        assert!(!before.metadata_only && !before.cap_reached && !before.incomplete);
        let mtime = std::fs::metadata(base.join("big"))
            .unwrap()
            .modified()
            .unwrap();
        let mut edited = vec![1u8; 17 * 1024 * 1024];
        edited[9 * 1024 * 1024] = 2;
        std::fs::write(base.join("big"), &edited).unwrap();
        std::fs::File::options()
            .write(true)
            .open(base.join("big"))
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert_ne!(snap().await.project_digest, before.project_digest);
        // Past a safety bound a deliverable file is metadata-only and the observation incomplete.
        let (_, flags) = tree_within(
            &base,
            b"big\0",
            b"",
            None,
            &Default::default(),
            (1024, u64::MAX, Duration::from_secs(60)),
        )
        .unwrap();
        assert!(flags.metadata_only && flags.cap_reached && flags.incomplete);
        let (_, flags) = tree_within(
            &base,
            b"big\0",
            b"",
            None,
            &Default::default(),
            (u64::MAX, 1024, Duration::from_secs(60)),
        )
        .unwrap();
        assert!(flags.incomplete && flags.cap_reached);
        let (_, flags) = tree_within(
            &base,
            b"big\0",
            b"",
            None,
            &Default::default(),
            (u64::MAX, u64::MAX, Duration::ZERO),
        )
        .unwrap();
        assert!(flags.incomplete);
        // A special file (fifo) cannot be content-hashed: incomplete.
        let fifo = std::ffi::CString::new(base.join("pipe").to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let (_, flags) = tree_within(
            &base,
            b"pipe\0",
            b"",
            None,
            &Default::default(),
            (u64::MAX, u64::MAX, Duration::from_secs(60)),
        )
        .unwrap();
        assert!(flags.incomplete && flags.metadata_only);
        std::fs::remove_file(base.join("pipe")).unwrap();
        std::fs::remove_file(base.join("big")).unwrap();
        // A nested checkout deeper than the observation depth is incomplete, not clean.
        let mut deep = base.join("nested");
        for i in 0..6 {
            deep = deep.join(format!("n{i}"));
            init_repo(&deep);
        }
        assert!(snap().await.incomplete);
    }
    #[tokio::test]
    #[ignore = "requires a real host verifier; mandatory in extracted Dev qualification"]
    async fn desktop_qualification_nested_verifier() {
        let f = Fixture::new();
        init_repo(&f.0);
        let reference = qualification_verifier(f.0.clone())
            .await
            .expect("the candidate must produce a complete native verification receipt");
        assert!(reference.starts_with("native-command:"));
    }

    #[test]
    fn qualification_verifier_refuses_incomplete_or_different_receipts() {
        let valid = json!({
            "profile":"native-readonly-landlock",
            "observation":{"complete":true,"output_truncated":false,"failure":null,
                "exit_code":0,"stdout":"confirmed","stderr":""}
        });
        assert!(clean_verifier_receipt(&valid, "confirmed"));
        for (field, value) in [
            ("complete", json!(false)),
            ("output_truncated", json!(true)),
            ("failure", json!("command_signalled")),
            ("exit_code", json!(1)),
            ("exit_code", Value::Null),
            ("stdout", json!("confirmed\n")),
            ("stderr", json!("diagnostic")),
        ] {
            let mut bad = valid.clone();
            bad["observation"][field] = value;
            assert!(!clean_verifier_receipt(&bad, "confirmed"), "{field}");
        }
        let mut missing_failure = valid.clone();
        missing_failure["observation"]
            .as_object_mut()
            .unwrap()
            .remove("failure");
        assert!(!clean_verifier_receipt(&missing_failure, "confirmed"));
        let mut wrong_profile = valid;
        wrong_profile["profile"] = json!("host");
        assert!(!clean_verifier_receipt(&wrong_profile, "confirmed"));
    }

    #[tokio::test]
    async fn readonly_verifier_reads_project_but_cannot_mutate_or_read_private_store() {
        let f = Fixture::new();
        if !sandbox_available(&f.0).await {
            // The actual verifier refused before running any proposed command.
            assert_eq!(
                std::fs::read_to_string(f.0.join("file")).unwrap(),
                "confirmed"
            );
            return;
        }
        let run = |args: Vec<String>| {
            let root = f.0.clone();
            async move { verify(root, &args).await }
        };
        let r = run(vec!["/bin/cat".into(), "file".into()]).await.unwrap();
        assert_eq!(r["observation"]["exit_code"], 0);
        assert_eq!(r["observation"]["stdout"], "confirmed");
        let r = run(vec!["/usr/bin/touch".into(), "created".into()])
            .await
            .unwrap();
        // An overlay accepts the write; the fallback refuses it. Neither
        // may change the reviewed project on disk.
        assert_eq!(r["observation"]["complete"], true);
        assert!(r["observation"]["exit_code"].is_number());
        assert!(!f.0.join("created").exists());
        let r = run(vec!["/bin/cat".into(), ".cortex-dev/private".into()])
            .await
            .unwrap();
        assert_ne!(r["observation"]["exit_code"], 0);
        assert_eq!(r["observation"]["stdout"], "");
        let r = run(vec![
            "/usr/bin/truncate".into(),
            "-s".into(),
            "0".into(),
            "file".into(),
        ])
        .await
        .unwrap();
        assert_eq!(r["observation"]["complete"], true);
        assert!(r["observation"]["exit_code"].is_number());
        assert_eq!(
            std::fs::read_to_string(f.0.join("file")).unwrap(),
            "confirmed"
        );
    }
    #[tokio::test]
    async fn verifier_reads_host_tools_and_limits_live_writes() {
        let fixture = Fixture::new();
        let root = fixture.0.join("checkout");
        let home = fixture.0.join("account");
        let host_input = home.join("host-input");
        std::fs::create_dir(&home).unwrap();
        std::fs::write(&host_input, "benign host input\n").unwrap();
        std::fs::create_dir(&root).unwrap();
        git_cmd(&root, &["init"]);
        std::fs::write(root.join(".gitignore"), "/outputs/\n").unwrap();
        std::fs::create_dir(root.join("outputs")).unwrap();
        std::fs::write(root.join("main.c"), "int main(void) { return 0; }\n").unwrap();
        for name in [".cortex", ".cortex-dev"] {
            let store = root.join(name);
            std::fs::create_dir(&store).unwrap();
            std::fs::write(store.join("private"), "synthetic").unwrap();
        }
        if !sandbox_available(&root).await {
            return;
        }

        let environment = BTreeMap::from([
            ("HOME".into(), home.into_os_string()),
            ("PATH".into(), "/usr/bin:/bin".into()),
        ]);
        verification_preflight_in(root.clone(), &json!([["cc"]]), environment.clone())
            .await
            .unwrap();
        let argv = [
            "/bin/sh".into(),
            "-ec".into(),
            r#"
                test "${CORTEX_BUILD_MOUNT-unset}" = ''
                test "$CARGO_TARGET_DIR" = "$TMPDIR/target"
                mkdir "$CARGO_TARGET_DIR"
                test "$(cat "$1")" = 'benign host input'
                if touch "$HOME/unapproved" 2>/dev/null; then exit 86; fi
                if cat .cortex/private 2>/dev/null || cat .cortex-dev/private 2>/dev/null; then exit 87; fi
                cc main.c -o "$TMPDIR/compiler-probe"
                "$TMPDIR/compiler-probe"
                printf 'retained\n' > outputs/marker
                if (printf 'refused\n' > "$2") 2>/dev/null; then exit 88; fi
                printf '%s\n' "$TMPDIR"
            "#.into(),
            "verifier-fixture".into(),
            host_input.to_str().unwrap().into(),
            format!("/var/tmp/{}.marker", identity().unwrap()),
        ];
        let (_keep, cancel) = tokio::sync::watch::channel(false);
        let receipt = verify_in(root.clone(), &argv, cancel, Some(environment))
            .await
            .unwrap();
        let stdout = receipt["observation"]["stdout"].as_str().unwrap();
        assert!(clean_verifier_receipt(&receipt, stdout), "{receipt}");
        let scratch = Path::new(stdout.trim_end());
        assert!(scratch.is_absolute());
        assert!(!scratch.exists(), "private scratch survived");
        assert!(
            !Path::new(&argv[5]).exists(),
            "private /var/tmp write reached host"
        );
        assert!(!host_input.with_file_name("unapproved").exists());
        assert_eq!(
            std::fs::read_to_string(host_input).unwrap(),
            "benign host input\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("outputs/marker")).unwrap(),
            "retained\n"
        );
    }

    /// A confined verifier cannot be wrapped by `systemd-run`: it moves itself into its
    /// budgeted slice in `pre_exec` and its Landlock ruleset still applies afterwards.
    #[tokio::test]
    async fn a_confined_verifier_runs_in_a_budgeted_slice_when_the_host_offers_one() {
        let fixture = Fixture::new();
        let root = fixture.0.join("checkout");
        let home = fixture.0.join("account");
        std::fs::create_dir(&home).unwrap();
        std::fs::create_dir(&root).unwrap();
        git_cmd(&root, &["init"]);
        std::fs::write(root.join("main.c"), "int main(void) { return 0; }\n").unwrap();
        if !sandbox_available(&root).await {
            return;
        }
        let Some(probe) = tokio::task::spawn_blocking(crate::native_command_budget::acquire)
            .await
            .unwrap()
        else {
            eprintln!("skipped: no user manager or delegated cgroup");
            return;
        };
        drop(probe);
        let environment = BTreeMap::from([
            ("HOME".into(), home.clone().into_os_string()),
            ("PATH".into(), "/usr/bin:/bin".into()),
        ]);
        let argv = [
            "/bin/sh".into(),
            "-c".into(),
            "cat /proc/self/cgroup; if touch \"$HOME/unapproved\" 2>/dev/null; then exit 86; fi"
                .into(),
        ];
        let (_keep, cancel) = tokio::sync::watch::channel(false);
        let receipt = verify_in(root, &argv, cancel, Some(environment))
            .await
            .unwrap();
        let stdout = receipt["observation"]["stdout"].as_str().unwrap();
        assert!(clean_verifier_receipt(&receipt, stdout), "{receipt}");
        assert!(
            stdout.contains("cortexverify"),
            "ran in a budgeted slice: {stdout}"
        );
        assert!(
            !home.join("unapproved").exists(),
            "the ruleset still applies"
        );
    }

    #[tokio::test]
    async fn sandboxed_verifier_retains_only_bounded_output() {
        let f = Fixture::new();
        if !sandbox_available(&f.0).await {
            return;
        }
        let r = verify(
            f.0.clone(),
            &[
                "/usr/bin/head".into(),
                "-c".into(),
                "1048577".into(),
                "/dev/zero".into(),
            ],
        )
        .await
        .unwrap();
        // Device reads remain usable; full output limits still block a passing check.
        assert_eq!(r["observation"]["output_truncated"], true);
        assert_eq!(r["observation"]["complete"], false);
        assert_eq!(r["observation"]["exit_code"], 0);
        assert_eq!(r["observation"]["failure"], "command_output_limit");
    }
    #[test]
    fn stage_scanner_rejects_overlong_lines_and_carries_split_records() {
        let mut stages = TestFastFailures::default();
        stages.push(&[b'x'; 100]);
        stages.push(&[b'x'; 100]);
        stages.push(b"test-fast: step=1 stage=ui exit=1\n");
        stages.push(b"test-fast: step=2 stage=remote");
        stages.push(b" exit=124\n");
        stages.push(b"test-fast: step=3 stage=/private/path exit=23\n");
        assert_eq!(stages.records, "test-fast: step=2 stage=remote exit=124\n");
    }

    #[test]
    fn suite_scanner_retains_unique_bounded_rust_failures_only() {
        let mut stages = TestFastFailures::default();
        stages.push(br#"test-fast: rust-failure {"kind":"test","name":"module::"#);
        stages.push(b"fails\",\"harness\":\"test_bin\"}\n");
        stages.push(
            b"cargo output: test-fast: rust-failure {\"kind\":\"test\",\"name\":\"spoof\"}\n",
        );
        stages.push(b"test-fast: rust-failure {\"kind\":\"test\",\"name\":\"/home/user/token\"}\n");
        stages.push(b"test-fast: rust-failure {\"kind\":\"test\",\"name\":\"module::fails\",\"harness\":\"test_bin\"}\n");
        for i in 0..64 {
            stages.push(
                format!(
                    "test-fast: rust-failure {{\"kind\":\"harness\",\"name\":\"suite-{i}\"}}\n"
                )
                .as_bytes(),
            );
        }
        assert_eq!(stages.rust.len(), MAX_RUST_FAILURES);
        assert_eq!(stages.rust[0].name, "module::fails");
        assert_eq!(stages.rust[0].harness.as_deref(), Some("test_bin"));
        assert_eq!(stages.rust[1].name, "suite-0");
        assert!(stages.records.is_empty());
    }

    #[tokio::test]
    async fn capture_retains_stage_after_both_streams_fill() {
        let f = Fixture::new();
        let c = command(
            &f.0,
            &[
                "/bin/sh".into(),
                "-c".into(),
                concat!(
                    "awk 'BEGIN {for (i=0;i<30000;i++) ",
                    "print \"test result: ok. 35 passed; 0 failed; 0 ignored\"}'; ",
                    "head -c 1048577 /dev/zero >&2; ",
                    "printf '\\ntest-fast: step=28 stage=ui-display exit=23\\n' >&2; exit 1"
                )
                .into(),
            ],
        );
        let (_cancel, receiver) = tokio::sync::watch::channel(false);
        let r = capture_limited(c, Duration::from_secs(10), receiver, OUTPUT, true)
            .await
            .unwrap();
        assert!(r.truncated);
        assert!(!r.complete);
        assert_eq!(r.code, Some(1));
        assert_eq!(r.failure, Some("command_output_limit"));
        assert_eq!(r.stdout.len(), OUTPUT);
        assert_eq!(r.stderr.len(), OUTPUT);
        assert!(r.stderr.iter().all(|byte| *byte == 0));
        assert_eq!(
            r.test_fast_failures,
            "test-fast: step=28 stage=ui-display exit=23\n"
        );
    }

    const RESTART_HOLDER: &str =
        "restart-failure: holder pid=4001 start=111 comm=codex-acp why=cwd_unreadable errno=13";

    #[test]
    fn restart_scanner_keeps_distinct_valid_records_and_counts_every_refusal() {
        let mut scan = TestFastFailures::default();
        // A record split across reads, then the same record again.
        scan.push(b"restart-failure: holder pid=4001 start=111 comm=codex-");
        scan.push(b"acp why=cwd_unreadable errno=13\n");
        scan.push(format!("{RESTART_HOLDER}\n").as_bytes());
        // Refused: a path in a field, an overlong line in one read, an overlong line
        // across reads, invalid UTF-8; and a line that merely mentions the marker.
        scan.push(b"restart-failure: holder pid=1 start=2 comm=/etc/passwd\n");
        scan.push(
            format!(
                "restart-failure: snapshot opaque=1 why={}\n",
                "w".repeat(700)
            )
            .as_bytes(),
        );
        scan.push(b"restart-failure: snapshot opaque=1 why=");
        scan.push(&[b'w'; 400]);
        scan.push(&[b'w'; 400]);
        scan.push(b"\n");
        scan.push(b"restart-failure: holder pid=1 start=2 why=\xff\xfe\n");
        scan.push(b"note restart-failure: holder pid=1 start=2\n");
        scan.push(b"test-fast: step=1 stage=ui exit=1\n");
        assert_eq!(scan.restart, [RESTART_HOLDER]);
        assert_eq!((scan.restart_dropped, scan.restart_rejected), (0, 4));
        assert_eq!(scan.records, "test-fast: step=1 stage=ui exit=1\n");

        // The stdout scan keeps restart records only.
        let mut only = TestFastFailures {
            scan: Scan::RestartOnly,
            ..TestFastFailures::default()
        };
        only.push(format!("test-fast: step=1 stage=ui exit=1\n{RESTART_HOLDER}\n").as_bytes());
        assert_eq!((only.records.as_str(), only.restart.len()), ("", 1));

        // More distinct records than the bound: the first ones stay, the rest is counted.
        for pid in 0..20 {
            scan.push(format!("restart-failure: holder pid={pid} start=1\n").as_bytes());
        }
        assert_eq!(scan.restart.len(), MAX_RESTART_RECORDS);
        assert_eq!(scan.restart[0], RESTART_HOLDER);
        assert_eq!(scan.restart_dropped, 9);
        let text = restart_text(&only, &scan);
        assert_eq!(text.lines().count(), MAX_RESTART_RECORDS + 1);
        assert_eq!(
            text.lines().last().unwrap(),
            "restart-failure: capture_overflow dropped=9 rejected=4"
        );
        assert!(text.lines().all(restart_failure_record));
        assert_eq!(
            restart_text(&TestFastFailures::default(), &TestFastFailures::default()),
            ""
        );
    }

    #[tokio::test]
    async fn capture_retains_restart_records_after_both_streams_fill() {
        let f = Fixture::new();
        let c = command(
            &f.0,
            &[
                "/bin/sh".into(),
                "-c".into(),
                concat!(
                    "awk 'BEGIN {for (i=0;i<30000;i++) ",
                    "print \"test result: ok. 35 passed; 0 failed; 0 ignored\"}'; ",
                    "printf '%s\\n' 'restart-failure: deadline what=restart_signal_deadline'; ",
                    "head -c 1048577 /dev/zero | tr '\\0' x >&2; ",
                    "printf '\\n%s\\n' 'restart-failure: holder pid=4001 start=111 comm=codex-acp why=cwd_unreadable errno=13' ",
                    "'restart-failure: holder pid=1 start=2 comm=/home/user/.ssh/id_rsa' ",
                    "'test-fast: step=1 stage=cargo exit=101' >&2; exit 1"
                )
                .into(),
            ],
        );
        let (_cancel, receiver) = tokio::sync::watch::channel(false);
        let r = capture_limited(c, Duration::from_secs(20), receiver, OUTPUT, true)
            .await
            .unwrap();
        // Both raw prefixes are full and carry no record; both records survive.
        assert!(r.truncated && !r.complete);
        assert_eq!((r.stdout.len(), r.stderr.len()), (OUTPUT, OUTPUT));
        assert!(!String::from_utf8_lossy(&r.stdout).contains("restart-failure"));
        assert_eq!(
            r.restart_failures,
            "restart-failure: deadline what=restart_signal_deadline\n".to_owned()
                + RESTART_HOLDER
                + "\nrestart-failure: capture_overflow dropped=0 rejected=1\n"
        );
        assert_eq!(
            r.test_fast_failures,
            "test-fast: step=1 stage=cargo exit=101\n"
        );
        // An ordinary (non test-fast) capture never reads the marker.
        let c = command(
            &f.0,
            &[
                "/bin/sh".into(),
                "-c".into(),
                "printf 'restart-failure: deadline what=x\\n'".into(),
            ],
        );
        let (_cancel, receiver) = tokio::sync::watch::channel(false);
        let r = capture_limited(c, Duration::from_secs(10), receiver, OUTPUT, false)
            .await
            .unwrap();
        assert_eq!(r.restart_failures, "");
    }

    /// The two real consumers together: the verifier capture of a `test-fast` run whose
    /// raw prefixes are full, then the runtime's `verification_diagnostics` over the
    /// retained receipt. Forty long matching lines come first and exhaust the excerpt
    /// budget on their own; the holder records still lead the excerpt.
    #[tokio::test]
    async fn saturated_noisy_hostile_restart_failure_reaches_the_runtime_excerpt() {
        let f = Fixture::new();
        let script = concat!(
            "awk 'BEGIN {s=\"\"; for (j=0;j<310;j++) s=s \"n\"; ",
            "for (i=0;i<40;i++) print \"warning: unit-test fixture path failed validation \" s}'; ",
            "awk 'BEGIN {for (i=0;i<30000;i++) print \"test result: ok. 35 passed; 0 failed; 0 ignored\"}'; ",
            "printf '%s\\n' 'thread main panicked at tests/native_desktop.rs:1:1:' ",
            "'restart-failure: deadline what=restart_signal_deadline state=RECOVERING_native_session_outcome_unknown' ",
            "'restart-failure: summary view=registry decisions=3 startup_fenced=1 recheck_clear=1 settled_events=0' ",
            "'restart-failure: holder pid=4001 start=111 comm=codex-acp why=cwd_unreadable errno=13 seen=startup_fenced now=alive' ",
            "'restart-failure: holder pid=9 start=9 why=$(cat_/etc/shadow) token=sk-secret' ",
            "'restart-failure: snapshot opaque=1 who=owned_blocker'; ",
            "head -c 1048577 /dev/zero | tr '\\0' x >&2; ",
            "printf '\\n%s\\n' 'Step 1: exit=101, 533.92s' 'test-fast: step=1 stage=cargo exit=101' >&2; exit 1"
        );
        let argv = [
            "/repo/scripts/cortex-xtask.sh".to_owned(),
            "test-fast".into(),
            "--only".into(),
            "cargo".into(),
        ];
        let (_cancel, receiver) = tokio::sync::watch::channel(false);
        let receipt = run_verifier(
            command(&f.0, &["/bin/sh".into(), "-c".into(), script.into()]),
            f.0.clone(),
            &argv,
            receiver,
            Duration::from_secs(30),
        )
        .await
        .unwrap();
        assert_eq!(receipt["observation"]["exit_code"], 1);
        assert_eq!(receipt["observation"]["output_truncated"], true);
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE runtime_requests(task_id, actor, operation, result_json)")
            .unwrap();
        db.execute(
            "INSERT INTO runtime_requests VALUES ('task', 'native-verifier-output', 'native_command_output', ?)",
            [receipt.to_string()],
        )
        .unwrap();
        let checks = [json!({
            "argv": argv,
            "complete": false,
            "exit_code": 1,
            "failure": "command_output_limit",
            "receipt_ref": receipt["tool_call_ref"]
        })];
        let diagnostics =
            cortex_core::lifecycle::completion::verification_diagnostics(&db, "task", &checks)
                .unwrap();
        let excerpt = diagnostics[0]["excerpt"].as_str().unwrap();
        let lines: Vec<&str> = excerpt.lines().collect();
        assert_eq!(
            &lines[..6],
            [
                "test-fast: step=1 stage=cargo exit=101",
                "restart-failure: deadline what=restart_signal_deadline state=RECOVERING_native_session_outcome_unknown",
                "restart-failure: summary view=registry decisions=3 startup_fenced=1 recheck_clear=1 settled_events=0",
                "restart-failure: holder pid=4001 start=111 comm=codex-acp why=cwd_unreadable errno=13 seen=startup_fenced now=alive",
                "restart-failure: snapshot opaque=1 who=owned_blocker",
                "restart-failure: excerpt_overflow dropped=0 rejected=1",
            ],
            "{excerpt}"
        );
        // The earlier matching noise keeps what is left of the budget, and nothing hostile leaks.
        assert!(lines.len() > 12 && lines[6..].iter().all(|l| l.starts_with("warning:")));
        assert!(excerpt.chars().count() <= 4000 && lines.len() <= 40);
        for leaked in ["shadow", "secret", "/etc"] {
            assert!(!excerpt.contains(leaked), "{leaked} leaked");
        }
    }

    /// Both layers saturated at once: the raw prefixes are full, the capture keeps 12 of 20
    /// distinct records and refuses 3 hostile lines, and the excerpt lists only 11. The
    /// final note carries the capture's counts and the excerpt's own: 8 + 1 dropped, 3 rejected.
    #[tokio::test]
    async fn both_layers_loss_counts_survive_into_the_final_excerpt_note() {
        let f = Fixture::new();
        let script = concat!(
            "head -c 1048577 /dev/zero | tr '\\0' x; echo; ",
            "i=1; while [ $i -le 20 ]; do echo \"restart-failure: holder pid=$i start=1\"; i=$((i+1)); done; ",
            "printf '%s\\n' 'restart-failure: holder pid=1 start=2 token=sk-secret' ",
            "'restart-failure: bogus x=1' 'restart-failure: /usr/bin/x'; ",
            "head -c 1048577 /dev/zero | tr '\\0' x >&2; ",
            "printf '\\n%s\\n' 'test-fast: step=1 stage=cargo exit=101' >&2; exit 1"
        );
        let argv = [
            "/repo/scripts/cortex-xtask.sh",
            "test-fast",
            "--only",
            "cargo",
        ];
        let receipt = run_script(&f, &argv, script).await;
        let excerpt = diagnostic_excerpt(&receipt, &argv);
        let records: Vec<&str> = excerpt
            .lines()
            .filter(|l| l.starts_with(RESTART_RECORD_PREFIX))
            .collect();
        assert_eq!(records.len(), MAX_RESTART_RECORDS, "{excerpt}");
        assert_eq!(
            *records.last().unwrap(),
            "restart-failure: excerpt_overflow dropped=9 rejected=3",
            "{excerpt}"
        );
        assert!(!excerpt.contains("capture_overflow"), "{excerpt}");
    }

    /// The credential-shaped value a test prints in otherwise valid record fields.
    const SENTINEL: &str = "sk-FAKE0123456789abcdef";

    /// Twenty short distinct valid records and nothing malformed: the capture keeps 12 and
    /// counts 8 drops, and the excerpt lists 11 plus the one merged note (9 dropped).
    #[tokio::test]
    async fn drop_only_overflow_reserves_the_note_inside_the_restart_budget() {
        let f = Fixture::new();
        let script = concat!(
            "i=1; while [ $i -le 20 ]; do echo \"restart-failure: holder pid=$i start=1\"; i=$((i+1)); done; ",
            "printf '%s\\n' 'test-fast: step=1 stage=cargo exit=101' >&2; exit 1"
        );
        let argv = [
            "/repo/scripts/cortex-xtask.sh",
            "test-fast",
            "--only",
            "cargo",
        ];
        let receipt = run_script(&f, &argv, script).await;
        let excerpt = diagnostic_excerpt(&receipt, &argv);
        let records: Vec<&str> = excerpt
            .lines()
            .filter(|l| l.starts_with(RESTART_RECORD_PREFIX))
            .collect();
        assert_eq!(records.len(), MAX_RESTART_RECORDS, "{excerpt}");
        assert_eq!(
            *records.last().unwrap(),
            "restart-failure: excerpt_overflow dropped=9 rejected=0",
            "{excerpt}"
        );
        assert!(!excerpt.contains("capture_overflow"), "{excerpt}");
    }

    /// Contention between the classes through both real consumers: fourteen history holders
    /// fill the stdout capture before the decision-bound records (the stalled deadline, the
    /// latest fence's membership, a saved final look and the latest fence's holder) arrive on
    /// stderr. The capture keeps all four and gives up only history; the excerpt does the same
    /// under its own bounds; a duplicate and a contradictory look are counted, not listed.
    #[tokio::test]
    async fn decision_bound_records_displace_history_in_the_capture_and_the_excerpt() {
        const DEADLINE: &str =
            "restart-failure: deadline what=held_peer_exit_after_gate_removed state=unknown";
        const FENCE: &str =
            "restart-failure: fence state=fenced last=recheck:fenced@15 named=1 more=0 after=0";
        const LOOK: &str =
            "restart-failure: look pid=4101 registered=200 now=unknown why=stat_unreadable";
        const LATEST: &str = "restart-failure: holder pid=9000 start=779000 why=cwd_in_project seen=recheck_fenced latest=yes";
        let f = Fixture::new();
        let script = format!(
            "i=0; while [ $i -lt 14 ]; do echo \"restart-failure: holder pid=$((1000+i)) start=1 why=cwd_in_project seen=startup_fenced\"; i=$((i+1)); done; \
             printf '%s\\n' '{DEADLINE}' '{FENCE}' '{LOOK}' '{LATEST}' '{LOOK}' \
             'restart-failure: look pid=4101 registered=200 now=alive why=zombie' \
             'test-fast: step=1 stage=cargo exit=101' >&2; exit 1"
        );
        let argv = [
            "/repo/scripts/cortex-xtask.sh",
            "test-fast",
            "--only",
            "cargo",
        ];
        let receipt = run_script(&f, &argv, &script).await;
        let holders: Vec<String> = (0..8)
            .map(|i| {
                format!(
                    "restart-failure: holder pid={} start=1 why=cwd_in_project seen=startup_fenced",
                    1000 + i
                )
            })
            .collect();
        // Capture: history 1000..=1007 stay in arrival order, then the four records that
        // displaced the four newest history holders; 2 + 4 dropped, 1 refused.
        assert_eq!(
            receipt["observation"]["restart_failures"],
            format!(
                "{}\n{DEADLINE}\n{FENCE}\n{LOOK}\n{LATEST}\nrestart-failure: capture_overflow dropped=6 rejected=1\n",
                holders.join("\n")
            )
        );
        // Excerpt: the decision-bound records and the latest holder are listed, then history
        // up to the bound (7 of 8); everything it gave up is in the one merged note.
        let excerpt = diagnostic_excerpt(&receipt, &argv);
        let records: Vec<&str> = excerpt
            .lines()
            .filter(|l| l.starts_with(RESTART_RECORD_PREFIX))
            .collect();
        assert_eq!(records.len(), MAX_RESTART_RECORDS, "{excerpt}");
        for kept in [DEADLINE, FENCE, LOOK, LATEST] {
            assert!(records.contains(&kept), "{kept} lost from:\n{excerpt}");
        }
        assert_eq!(records[0], holders[0]);
        assert!(
            records.contains(&holders[6].as_str()) && !records.contains(&holders[7].as_str()),
            "{excerpt}"
        );
        assert_eq!(
            *records.last().unwrap(),
            "restart-failure: excerpt_overflow dropped=7 rejected=1",
            "{excerpt}"
        );
        assert!(
            !excerpt.contains("capture_overflow") && !excerpt.contains("zombie"),
            "{excerpt}"
        );
    }

    /// The unconfirmed release of the owned blocker and an unknown peer with an oversized
    /// registered start (`registered=unknown`) are canonical records through the real capture
    /// and the real excerpt, while the oversized decimal itself is refused, never retained.
    #[tokio::test]
    async fn an_unconfirmed_release_and_an_unknown_registered_start_survive_the_capture() {
        const DEADLINE: &str = "restart-failure: deadline what=owned_blocker_release_unreaped state=owned_blocker_alive";
        const LOOK: &str = "restart-failure: look pid=4001 registered=111 now=alive why=match";
        const UNKNOWN: &str = "restart-failure: look pid=4002 registered=unknown now=unknown why=registered_unparseable";
        const OVERSIZED: &str = "restart-failure: look pid=4002 registered=18446744073709551616 now=unknown why=registered_unparseable";
        let f = Fixture::new();
        let script = format!(
            "printf '%s\\n' '{DEADLINE}' '{LOOK}' '{UNKNOWN}' '{OVERSIZED}' \
             'test-fast: step=1 stage=cargo exit=101' >&2; exit 1"
        );
        let argv = [
            "/repo/scripts/cortex-xtask.sh",
            "test-fast",
            "--only",
            "cargo",
        ];
        let receipt = run_script(&f, &argv, &script).await;
        assert_eq!(
            receipt["observation"]["restart_failures"],
            format!("{DEADLINE}\n{LOOK}\n{UNKNOWN}\nrestart-failure: capture_overflow dropped=0 rejected=1\n")
        );
        let excerpt = diagnostic_excerpt(&receipt, &argv);
        for kept in [DEADLINE, LOOK, UNKNOWN] {
            assert!(
                excerpt.lines().any(|l| l == kept),
                "{kept} lost from:\n{excerpt}"
            );
        }
        assert!(!excerpt.contains("18446744073709551616"), "{excerpt}");
    }

    /// A raw marker line inside the three-line context of a panic heading is never copied:
    /// the canonical record and the neighbouring ordinary lines survive, the sentinel does not.
    #[tokio::test]
    async fn raw_marker_in_panic_context_never_reaches_the_excerpt() {
        let f = Fixture::new();
        let script = format!(
            "printf '%s\\n' \
             'thread main panicked at tests/x.rs:1:1:' \
             'restart-failure: holder pid=4001 start=111 comm=codex-acp why={SENTINEL}' \
             'ordinary context after the marker' \
             'restart-failure: bogus x=1' >&2; \
             printf '%s\\n' 'test-fast: step=1 stage=cargo exit=101' >&2; exit 1"
        );
        let argv = [
            "/repo/scripts/cortex-xtask.sh",
            "test-fast",
            "--only",
            "cargo",
        ];
        let receipt = run_script(&f, &argv, &script).await;
        let excerpt = diagnostic_excerpt(&receipt, &argv);
        assert!(
            excerpt.contains("restart-failure: holder pid=4001 start=111 comm=codex-acp why=other"),
            "{excerpt}"
        );
        assert!(
            excerpt.contains("ordinary context after the marker"),
            "{excerpt}"
        );
        assert!(excerpt.contains("panicked at"), "{excerpt}");
        assert!(
            !excerpt.contains("FAKE") && !excerpt.contains("sk-"),
            "{excerpt}"
        );
        assert!(!excerpt.contains("bogus"), "{excerpt}");
    }

    async fn run_script(f: &Fixture, argv: &[&str], script: &str) -> Value {
        let (_cancel, receiver) = tokio::sync::watch::channel(false);
        run_verifier(
            command(&f.0, &["/bin/sh".into(), "-c".into(), script.into()]),
            f.0.clone(),
            &argv.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>(),
            receiver,
            Duration::from_secs(30),
        )
        .await
        .unwrap()
    }

    fn diagnostic_excerpt(receipt: &Value, argv: &[&str]) -> String {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE runtime_requests(task_id, actor, operation, result_json)")
            .unwrap();
        db.execute(
            "INSERT INTO runtime_requests VALUES ('task', 'native-verifier-output', 'native_command_output', ?)",
            [receipt.to_string()],
        )
        .unwrap();
        let checks = [json!({
            "argv": argv,
            "complete": true,
            "exit_code": 1,
            "failure": null,
            "receipt_ref": receipt["tool_call_ref"]
        })];
        cortex_core::lifecycle::completion::verification_diagnostics(&db, "task", &checks)
            .unwrap()
            .first()
            .map(|d| d["excerpt"].as_str().unwrap().to_owned())
            .unwrap_or_default()
    }

    /// Both real consumers over a credential-shaped value in fields whose syntax is valid:
    /// the capture keeps a typed record without it, and the runtime's excerpt lists that
    /// record, never the raw line the test printed (which stays in the raw prefix).
    #[tokio::test]
    async fn a_credential_shaped_value_in_a_valid_field_never_reaches_the_excerpt() {
        let f = Fixture::new();
        let script = format!(
            "printf '%s\\n' \
             'restart-failure: deadline what=restart_signal_deadline state={SENTINEL}' \
             'restart-failure: holder pid=4001 start=111 comm=codex-acp why={SENTINEL} now={SENTINEL} who=owned_blocker' \
             'restart-failure: holder pid=4002 start=222 comm=sk-FAKE0123456 why=cwd_in_project' \
             'restart-failure: summary view={SENTINEL} decisions=1' \
             'restart-failure: capture_overflow dropped=0 rejected=0' \
             'restart-failure: excerpt_overflow dropped=0 rejected=0' \
             'restart-failure: holder pid=4003 start={SENTINEL}' \
             'error: ordinary failure' >&2; \
             printf '%s\\n' 'test-fast: step=1 stage=cargo exit=101' >&2; exit 1"
        );
        let argv = [
            "/repo/scripts/cortex-xtask.sh",
            "test-fast",
            "--only",
            "cargo",
        ];
        let receipt = run_script(&f, &argv, &script).await;
        assert_eq!(
            receipt["observation"]["restart_failures"],
            "restart-failure: deadline what=restart_signal_deadline state=unclassified\n\
             restart-failure: holder pid=4001 start=111 comm=codex-acp why=other now=unknown who=owned_blocker\n\
             restart-failure: holder pid=4002 start=222 comm=other why=cwd_in_project\n\
             restart-failure: summary view=other decisions=1\n\
             restart-failure: capture_overflow dropped=0 rejected=3\n"
        );
        let excerpt = diagnostic_excerpt(&receipt, &argv);
        assert_eq!(
            excerpt,
            "test-fast: step=1 stage=cargo exit=101\n\
             restart-failure: deadline what=restart_signal_deadline state=unclassified\n\
             restart-failure: holder pid=4001 start=111 comm=codex-acp why=other now=unknown who=owned_blocker\n\
             restart-failure: holder pid=4002 start=222 comm=other why=cwd_in_project\n\
             restart-failure: summary view=other decisions=1\n\
             restart-failure: excerpt_overflow dropped=0 rejected=3\n\
             error: ordinary failure\n"
        );
        assert!(!excerpt.contains("FAKE") && !excerpt.contains("sk-"));
    }

    /// A command that is not a `test-fast` run keeps no restart capture and promotes no
    /// record: its output is ordinary text.
    #[tokio::test]
    async fn a_command_other_than_test_fast_gets_no_restart_priority() {
        let f = Fixture::new();
        let script = format!(
            "printf '%s\\n' \
             'restart-failure: holder pid=4001 start=111 comm=codex-acp why={SENTINEL}' \
             'restart-failure: summary view=registry decisions=1' \
             'error: boom'; exit 1"
        );
        for argv in [
            ["/bin/sh", "-c", "false"],
            ["/repo/scripts/cortex-xtask.sh", "check-generated", ""],
            ["/repo/scripts/other.sh", "test-fast", ""],
        ] {
            let receipt = run_script(&f, &argv, &script).await;
            assert!(
                receipt["observation"].get("restart_failures").is_none(),
                "{argv:?}"
            );
            let excerpt = diagnostic_excerpt(&receipt, &argv);
            assert_eq!(excerpt, "error: boom\n", "{argv:?}: {excerpt}");
        }
    }

    #[tokio::test]
    async fn a_closed_verifier_fence_prevents_the_next_process_from_starting() {
        let fixture = Fixture::new();
        let marker = fixture.0.join("next-verification-started");
        let command = command(
            &fixture.0,
            &["/usr/bin/touch".into(), marker.to_str().unwrap().into()],
        );
        let (_cancel, cancelled) = tokio::sync::watch::channel(false);
        let (shutdown, stopped) = tokio::sync::watch::channel(false);
        shutdown.send_replace(true);

        let result = capture_with_shutdown(
            command,
            Duration::from_secs(2),
            cancelled,
            OUTPUT,
            false,
            Some(stopped),
        )
        .await;
        let Err(error) = result else {
            panic!("a verification process ran after quiesce");
        };
        assert_eq!(
            error.code(),
            crate::native_driver::verification::SERVICE_STOPPED
        );
        assert!(!marker.exists());
    }

    #[tokio::test]
    async fn capture_distinguishes_timeout_signal_refusal_and_output_limit() {
        // Capture itself does not need a user namespace. Keep this test active
        // even where the real sandbox must fail closed before executing argv.
        let f = Fixture::new();
        let mut c = command(
            &f.0,
            &[
                "/usr/bin/head".into(),
                "-c".into(),
                "1048577".into(),
                "/dev/zero".into(),
            ],
        );
        c.env_clear();
        let (_cancel, receiver) = tokio::sync::watch::channel(false);
        let r = capture(c, Duration::from_secs(2), receiver).await.unwrap();
        assert!(r.truncated);
        assert!(!r.complete);
        assert_eq!(r.code, Some(0));
        assert_eq!(r.failure, Some("command_output_limit"));
        assert_eq!(r.stdout.len(), OUTPUT);
        let c = command(&f.0, &["/bin/sleep".into(), "2".into()]);
        let (_cancel, receiver) = tokio::sync::watch::channel(false);
        let r = capture(c, Duration::from_millis(20), receiver)
            .await
            .unwrap();
        assert!(!r.complete);
        assert_eq!(r.code, None);
        assert_eq!(r.failure, Some("command_timeout"));
        assert!(!r.truncated);

        let (_cancel, receiver) = tokio::sync::watch::channel(false);
        let c = command(
            &f.0,
            &["/bin/sh".into(), "-c".into(), "kill -TERM $$".into()],
        );
        let r = capture(c, Duration::from_secs(2), receiver).await.unwrap();
        assert!(!r.complete);
        assert_eq!(r.code, None);
        assert_eq!(r.failure, Some("command_signalled"));

        // A program's own nonzero exit (including a refusal) is terminal.
        let (_cancel, receiver) = tokio::sync::watch::channel(false);
        let c = command(&f.0, &["/bin/sh".into(), "-c".into(), "exit 2".into()]);
        let r = capture(c, Duration::from_secs(2), receiver).await.unwrap();
        assert!(r.complete);
        assert_eq!(r.code, Some(2));
        assert_eq!(r.failure, None);

        let (_cancel, receiver) = tokio::sync::watch::channel(true);
        let c = command(&f.0, &["/bin/sleep".into(), "2".into()]);
        let r = PROCESS_SPAWN_OBSERVER
            .scope(
                Box::new(|_| panic!("cancelled command reached process spawn")),
                capture(c, Duration::from_secs(2), receiver),
            )
            .await
            .unwrap();
        assert!(!r.complete);
        assert_eq!(r.code, None);
        assert_eq!(r.failure, Some("stop_origin_unknown"));
    }

    /// Runs one verifier invocation with a deterministic test budget through the same
    /// join, capture, `finish` and receipt path production uses. Acquisition, headroom
    /// and shutdown entry stay production-only; the fixture supplies the one budget input.
    async fn run_verifier_with_fixture(
        command: Command,
        root: PathBuf,
        argv: &[String],
        cancel: tokio::sync::watch::Receiver<bool>,
        deadline: Duration,
        budget: crate::native_command_budget::Budget,
    ) -> CoreResult<Value> {
        run_verifier_settle(
            command,
            root,
            argv,
            cancel,
            deadline,
            crate::native_driver::verification::shutdown_fence(),
            None,
            Some(budget),
        )
        .await
    }

    /// An ordinary `SIGKILL` of the direct child settles at the production boundary as a
    /// real signal with no killer identity. The single invocation receives a
    /// deterministic fixture budget through the same join, capture, `finish` and receipt
    /// path production uses, so an omitted budget, a skipped settlement or another
    /// settlement source fails here. The fixture never touches a host cgroup.
    #[tokio::test]
    async fn an_ordinary_sigkill_settles_as_a_signal_without_an_attribution_query() {
        use crate::native_command_budget::settlement_fixture;
        let f = Fixture::new();
        let (_keep, cancel) = tokio::sync::watch::channel(false);
        let argv = [
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            // Die by SIGKILL as the direct child.
            "kill -9 $$".to_owned(),
        ];
        let (budget, observation) = settlement_fixture::Fixture::ordinary().into_parts();
        let receipt = run_verifier_with_fixture(
            command(&f.0, &argv),
            f.0.clone(),
            &argv,
            cancel,
            Duration::from_secs(30),
            budget,
        )
        .await
        .unwrap();
        let observed = &receipt["observation"];
        assert_eq!(observed["failure"], "command_signalled", "{receipt}");
        assert_eq!(observed["signal"], libc::SIGKILL, "{receipt}");
        assert_eq!(observed["complete"], false, "{receipt}");
        assert!(
            observed.get("memory_kill").is_none(),
            "no killer data: {receipt}"
        );
        // `Budget::finish` finalizes this invocation-owned observation. The exact
        // ordered pair fails an omitted or unfinalized budget, a skipped settlement and
        // any other settlement source. An ordinary signal's receipt exposes no memory
        // measurement; the fixture's distinct values are constrained at this boundary.
        assert_eq!(
            observation
                .finish()
                .expect("the production path must settle the fixture budget"),
            ["memory.events", "memory.peak"],
            "{receipt}"
        );
    }

    /// The cgroup lines the script prints for the shell itself and for its live sibling.
    /// `/proc/$$/cgroup` is the shell's own membership; `/proc/self/cgroup` would only
    /// name the `cat` process.
    fn member_cgroups(stdout: &str) -> (String, String) {
        let field = |name: &str| {
            stdout
                .lines()
                .find_map(|line| line.strip_prefix(name))
                .unwrap_or_else(|| panic!("missing {name:?} cgroup: {stdout}"))
                .to_owned()
        };
        (field("direct="), field("sibling="))
    }

    /// Require both members' `/proc/<pid>/cgroup` to name exactly `slice`. Equal lines
    /// alone are not evidence of the slice: both could sit in an inherited cgroup.
    fn slice_membership(slice: &str, direct: &str, sibling: &str) -> Result<(), String> {
        for (member, cgroup) in [("direct child", direct), ("sibling", sibling)] {
            if !cgroup
                .trim_start_matches("0::")
                .ends_with(&format!("/{slice}"))
            {
                return Err(format!("{member} cgroup {cgroup:?} is not in {slice}"));
            }
        }
        Ok(())
    }

    /// Both same-slice smoke cases: each member prints the cgroup it occupies while the
    /// sibling is alive, then both die by `SIGKILL`.
    fn same_slice_script() -> String {
        "echo \"direct=$(cat /proc/$$/cgroup)\"; \
         sleep 60 >/dev/null 2>&1 & p=$!; \
         echo \"sibling=$(cat /proc/$p/cgroup)\"; \
         kill -9 \"$p\"; kill -9 $$"
            .to_owned()
    }

    /// A real slice, when this host offers one, keeps an ordinary same-slice `SIGKILL` an
    /// ordinary signal. This smoke exercises ordinary process exits only: it induces no
    /// memory pressure and observes no killer decision. Without a user manager the same
    /// command still settles as an ordinary signal, unbudgeted.
    #[tokio::test]
    async fn a_same_slice_kill_of_another_member_is_an_ordinary_signal() {
        let f = Fixture::new();
        let (_keep, cancel) = tokio::sync::watch::channel(false);
        // The shell is the direct child; its background sibling shares the same slice.
        // Both print their cgroup, then both die by SIGKILL.
        let script = same_slice_script();
        let argv = ["/bin/sh".to_owned(), "-c".to_owned(), script];
        let log = AcquisitionLog::default();
        let receipt = ACQUISITION_OBSERVER
            .scope(
                log.clone(),
                run_verifier(
                    command(&f.0, &argv),
                    f.0.clone(),
                    &argv,
                    cancel,
                    Duration::from_secs(30),
                ),
            )
            .await
            .unwrap();
        let observed = &receipt["observation"];
        assert_eq!(observed["failure"], "command_signalled", "{receipt}");
        assert_eq!(observed["signal"], libc::SIGKILL);
        assert_eq!(observed["complete"], false);
        assert!(
            observed.get("memory_kill").is_none(),
            "no killer receipt is fabricated: {receipt}"
        );
        let stdout = observed["stdout"].as_str().unwrap_or_default();
        let (direct, sibling) = member_cgroups(stdout);
        // The branch comes from the exact `Option<Budget>` this invocation made, not from
        // the cgroup it is meant to check: a failed or omitted join cannot look unbudgeted.
        match log.decision() {
            Some(Some(acquired)) => {
                slice_membership(&acquired.slice, &direct, &sibling).unwrap_or_else(|error| {
                    panic!("budgeted same-slice smoke: {error}: {receipt}")
                });
                assert_eq!(
                    acquired.observation.finish(),
                    Ok(vec!["memory.events", "memory.peak"]),
                    "the same budget settled: {receipt}"
                );
                eprintln!(
                    "budgeted same-slice smoke: both members shared {}",
                    acquired.slice
                );
            }
            Some(None) => eprintln!(
                "unbudgeted same-slice smoke: the invocation made no budget decision; \
                 ordinary signal and sibling cgroup sharing only"
            ),
            None => panic!("run_verifier published no acquisition decision: {receipt}"),
        }
    }

    /// An acquisition whose child never joined must fail the same membership oracle, even
    /// though its budget settles normally: a `Some` decision can never report unbudgeted
    /// coverage. The input is invocation-local and needs no user manager.
    #[tokio::test]
    async fn an_acquired_but_unjoined_budget_fails_the_same_membership_oracle() {
        let f = Fixture::new();
        let (_keep, cancel) = tokio::sync::watch::channel(false);
        let script = same_slice_script();
        let argv = ["/bin/sh".to_owned(), "-c".to_owned(), script];
        let (budget, observation) = crate::native_command_budget::unjoined_invocation();
        let (slice, _) = budget.acquisition();
        let slice = slice.to_owned();
        let receipt = run_verifier_settle(
            command(&f.0, &argv),
            f.0.clone(),
            &argv,
            cancel,
            Duration::from_secs(30),
            crate::native_driver::verification::shutdown_fence(),
            None,
            Some(budget),
        )
        .await
        .unwrap();
        let observed = &receipt["observation"];
        assert_eq!(observed["failure"], "command_signalled", "{receipt}");
        let stdout = observed["stdout"].as_str().unwrap_or_default();
        let (direct, sibling) = member_cgroups(stdout);
        let error = slice_membership(&slice, &direct, &sibling)
            .expect_err("an unjoined budget must not pass the membership oracle");
        assert!(error.contains(&slice), "{error}");
        assert_eq!(
            observation.finish(),
            Ok(vec!["memory.events", "memory.peak"]),
            "the failure is membership, not settlement"
        );
    }

    /// A program the owner installed through a version manager (a `/usr/local/bin`-style
    /// link into a directory under the read-only home) is found by the coordinator's plan
    /// preflight exactly where the final verifier launch finds it, while a missing program
    /// is still refused.
    #[tokio::test]
    async fn preflight_resolves_bare_programs_on_the_verifier_search_path() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let f = Fixture::new();
        if !sandbox_available(&f.0).await {
            return;
        }
        let home = f.0.join("home");
        let installed = home.join(".nvm/versions/tool/v1/bin");
        std::fs::create_dir_all(&installed).unwrap();
        let program = installed.join("cortex-fixture-tool");
        std::fs::write(&program, "#!/bin/sh\necho fixture-tool-v1\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let links = f.0.join("local-bin");
        std::fs::create_dir(&links).unwrap();
        symlink(&program, links.join("cortex-fixture-tool")).unwrap();
        let project = f.0.join("project");
        std::fs::create_dir(&project).unwrap();
        std::fs::write(project.join("file"), "x").unwrap();
        let environment: BTreeMap<OsString, OsString> = [
            ("HOME".into(), home.clone().into_os_string()),
            (
                "PATH".into(),
                format!("{}:/usr/bin:/bin", links.display()).into(),
            ),
        ]
        .into();
        let (_cancel, receiver) = tokio::sync::watch::channel(false);
        let launched = verify_in(
            project.clone(),
            &["cortex-fixture-tool".into()],
            receiver,
            Some(environment.clone()),
        )
        .await
        .unwrap();
        assert_eq!(launched["observation"]["exit_code"], 0, "{launched}");
        assert_eq!(launched["observation"]["stdout"], "fixture-tool-v1\n");
        verification_preflight_in(
            project.clone(),
            &json!([["cortex-fixture-tool", "--version"]]),
            environment.clone(),
        )
        .await
        .expect("an installed program on the command search path is available");
        let missing = verification_preflight_in(
            project.clone(),
            &json!([["cortex-fixture-missing-tool"]]),
            environment.clone(),
        )
        .await
        .unwrap_err();
        assert_eq!(missing.code(), "verification_executable_unavailable");
        // The verifier resolves a launcher's inner program on the same tool path.
        verification_preflight_in(
            project.clone(),
            &json!([["timeout", "900", "cortex-fixture-tool", "--version"]]),
            environment.clone(),
        )
        .await
        .expect("a launcher's program on the command search path is available");
        let wrapped = verification_preflight_in(
            project.clone(),
            &json!([["timeout", "900", "cortex-fixture-missing-tool"]]),
            environment.clone(),
        )
        .await
        .unwrap_err();
        assert_eq!(wrapped.code(), "verification_executable_unavailable");
        // A link whose target is gone is not an installed program.
        std::fs::remove_file(&program).unwrap();
        let dangling =
            verification_preflight_in(project, &json!([["cortex-fixture-tool"]]), environment)
                .await
                .unwrap_err();
        assert_eq!(dangling.code(), "verification_executable_unavailable");
    }
    #[test]
    fn plan_preflight_checks_missing_parents_of_concrete_write_scopes() {
        let fixture = Fixture::new();
        let mut tasks = vec![json!({
            "id":"leaf", "role":"worker-backend-dev", "scope":["outer/inner/leaf"],
            "dependencies":[]
        })];
        let error = validate_plan_scope_availability(&fixture.0, &tasks).unwrap_err();
        assert_eq!(error.code(), "plan_scope_missing_parent");

        tasks.push(json!({
            "id":"parent", "role":"worker-backend-dev", "scope":["outer"], "dependencies":[]
        }));
        let unordered = validate_plan_scope_availability(&fixture.0, &tasks).unwrap_err();
        assert_eq!(unordered.code(), "plan_scope_missing_parent");
        tasks[0]["dependencies"] = json!(["parent"]);
        validate_plan_scope_availability(&fixture.0, &tasks).unwrap();

        tasks.pop();
        tasks[0]["dependencies"] = json!([]);
        std::fs::create_dir_all(fixture.0.join("outer/inner")).unwrap();
        validate_plan_scope_availability(&fixture.0, &tasks).unwrap();
    }

    /// The standard read-only file checks a plan may use (`test -f`, `grep -q`) are
    /// found where the verifier launches them, both on the owner's tool path and on
    /// the fixed system fallback (2026-11-25: a plan with them was refused).
    #[tokio::test]
    async fn preflight_finds_the_system_test_and_grep_programs() {
        let f = Fixture::new();
        if !sandbox_available(&f.0).await {
            return;
        }
        let checks = json!([["test", "-f", "file"], ["grep", "-q", "confirmed", "file"]]);
        verification_preflight(f.0.clone(), &checks)
            .await
            .expect("test and grep on the owner's tool path");
        let fallback: BTreeMap<OsString, OsString> =
            [("PATH".into(), "/nonexistent-tools".into())].into();
        verification_preflight_in(f.0.clone(), &checks, fallback)
            .await
            .expect("test and grep on the system fallback path");
    }
    #[tokio::test]
    async fn verifier_and_preflight_read_a_mode_0600_file_when_home_is_the_project() {
        let f = Fixture::new();
        if !sandbox_available(&f.0).await {
            return;
        }
        let owner_file = f.0.join("ordinary-0600.txt");
        std::fs::write(&owner_file, "owner-readable").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&owner_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let environment = BTreeMap::from([
            ("HOME".into(), f.0.clone().into_os_string()),
            ("PATH".into(), "/usr/bin:/bin".into()),
        ]);
        let receipt = verify_in(
            f.0.clone(),
            &[
                "/bin/grep".into(),
                "-q".into(),
                "owner-readable".into(),
                "ordinary-0600.txt".into(),
            ],
            tokio::sync::watch::channel(false).1,
            Some(environment.clone()),
        )
        .await
        .unwrap();
        assert_eq!(receipt["observation"]["complete"], true);
        assert_eq!(receipt["observation"]["exit_code"], 0);
        verification_preflight_in(
            f.0.clone(),
            &json!([["grep", "-q", "owner-readable", "ordinary-0600.txt"]]),
            environment,
        )
        .await
        .unwrap();
    }
    /// Exercise a real compiler through the same sandbox used by automatic verification.
    #[tokio::test]
    #[ignore = "requires TypeScript on the host verification PATH and the real verifier namespace"]
    async fn verifier_typescript_emits_to_invocation_scratch() {
        let project = Fixture::new();
        let source = project.0.join("input.ts");
        let original = "export const compiled: number = 42;\n";
        std::fs::write(&source, original).unwrap();
        let environment = crate::tool_path::environment();
        let argv = [
            "tsc",
            "--pretty",
            "false",
            "--skipLibCheck",
            "input.ts",
            "--outDir",
            "dist",
        ]
        .map(str::to_owned);
        verification_preflight_in(project.0.clone(), &json!([argv]), environment.clone())
            .await
            .expect("TypeScript and the real verifier namespace are required");
        let (_stop, cancel) = tokio::sync::watch::channel(false);
        let denied = verify_in(
            project.0.clone(),
            &argv,
            cancel.clone(),
            Some(environment.clone()),
        )
        .await
        .unwrap();
        assert_eq!(
            cortex_core::lifecycle::completion::verifier_environment(&denied["observation"], false),
            Some("verification_output_write_denied"),
            "{denied}"
        );
        let argv = ["/bin/sh", "-ec",
            r#"exec tsc --pretty false --skipLibCheck input.ts --listEmittedFiles --outDir "$TMPDIR/dist""#]
            .map(str::to_owned);
        verification_preflight_in(project.0.clone(), &json!([argv]), environment.clone())
            .await
            .unwrap();
        let emitted = verify_in(project.0.clone(), &argv, cancel, Some(environment))
            .await
            .unwrap();
        let stdout = emitted["observation"]["stdout"].as_str().unwrap();
        assert!(clean_verifier_receipt(&emitted, stdout), "{emitted}");
        let artifact = Path::new(stdout.trim().strip_prefix("TSFILE: ").expect(stdout));
        assert!(
            artifact.is_absolute() && artifact.ends_with("dist/input.js"),
            "{emitted}"
        );
        assert!(!artifact.exists(), "verifier scratch was not removed");
        assert!(
            !project.0.join("dist").exists(),
            "verifier wrote in reviewed source"
        );
        assert_eq!(std::fs::read_to_string(source).unwrap(), original);
    }

    /// Exercise npm's real prefix handling and a compiler in the installed local dependency tree.
    #[tokio::test]
    #[ignore = "requires npm, TypeScript and Landlock on the verification host"]
    async fn verifier_npm_build_isolates_dist_after_live_emit_denial() {
        let project = Fixture::new();
        init_repo(&project.0);
        let parent = Fixture::new();
        let root = parent.0.join("worktree");
        git_cmd(
            &project.0,
            &[
                "worktree",
                "add",
                "--detach",
                root.to_str().unwrap(),
                "HEAD",
            ],
        );
        std::fs::create_dir(root.join(".cortex-dev")).unwrap();
        std::fs::write(root.join(".cortex-dev/private"), "worktree-private").unwrap();
        let package = root.join("backend");
        let dependency = package.join("node_modules/fixture-input");
        let bin = package.join("node_modules/.bin");
        std::fs::create_dir_all(&dependency).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(root.join(".gitignore"), "node_modules/\ndist/\n").unwrap();
        std::fs::write(
            dependency.join("index.d.ts"),
            "export const order: number;\n",
        )
        .unwrap();
        let source =
            "import { order } from 'fixture-input'; export const checked: number = order;\n";
        std::fs::write(package.join("input.ts"), source).unwrap();
        let environment = crate::tool_path::environment();
        let tool_path = environment.get(std::ffi::OsStr::new("PATH")).unwrap();
        let tsc = std::env::split_paths(tool_path)
            .map(|dir| dir.join("tsc"))
            .find(|path| path.is_file())
            .expect("TypeScript executable on verifier PATH");
        std::os::unix::fs::symlink(tsc, bin.join("tsc")).unwrap();
        let script = format!(
            "tsc --pretty false --skipLibCheck input.ts --listEmittedFiles --outDir dist && \
             test -f dist/input.js && \
             ! (printf overwrite > input.ts) && \
             ! (printf overwrite > '{}') && \
             ! (printf overwrite > node_modules/fixture-input/index.d.ts) && \
             test -r '{}' && ! (printf overwrite > '{}') && ! cat '{}' && ! cat '{}'",
            package.join("input.ts").display(),
            project.0.join("lib").display(),
            project.0.join("lib").display(),
            project.0.join(".cortex-dev/private").display(),
            root.join(".cortex-dev/private").display(),
        );
        std::fs::write(
            package.join("package.json"),
            json!({"scripts":{"build":script}}).to_string(),
        )
        .unwrap();
        let argv = ["npm", "--prefix", "backend", "run", "build"].map(str::to_owned);
        verification_preflight_in(root.clone(), &json!([argv]), environment.clone())
            .await
            .unwrap();
        let (_stop, cancel) = tokio::sync::watch::channel(false);
        let deadline = Duration::from_secs(30);
        let sandbox = Sandbox::prepare_worktree_with_environment(
            &root,
            &project.0,
            &[],
            &[],
            environment.clone(),
        )
        .unwrap();
        let command = verifier_command(&sandbox, &argv, None).unwrap();
        let live = run_verifier(command, root.clone(), &argv, cancel.clone(), deadline)
            .await
            .unwrap();
        drop(sandbox);
        let digest = observe_result_checkout(root.clone()).await.unwrap().0;
        let wrong_prefix = ["npm", "--prefix", "elsewhere", "run", "build"].map(str::to_owned);
        let mut outside_dist = live.clone();
        outside_dist["argv"] = json!(wrong_prefix);
        let unchanged = crate::native_npm_verification::retry_denied_dist(
            root.clone(),
            Some(project.0.clone()),
            &wrong_prefix,
            outside_dist.clone(),
            Some(&digest),
            cancel.clone(),
            Some(environment.clone()),
            deadline,
        )
        .await;
        assert_eq!(unchanged, outside_dist);
        let refused = crate::native_npm_verification::retry_denied_dist(
            root.clone(),
            Some(project.0.clone()),
            &argv,
            live.clone(),
            Some("different source"),
            cancel.clone(),
            Some(environment.clone()),
            deadline,
        )
        .await;
        assert_eq!(
            refused["observation"]["failure"],
            crate::native_npm_verification::UNAVAILABLE
        );
        assert!(refused["observation"]["exit_code"].is_null());
        let receipt = crate::native_npm_verification::retry_denied_dist(
            root.clone(),
            Some(project.0.clone()),
            &argv,
            live.clone(),
            Some(&digest),
            cancel,
            Some(environment),
            deadline,
        )
        .await;
        assert_eq!(receipt["initial_live_verification"], live);
        assert_eq!(receipt["observation"]["complete"], true, "{receipt}");
        assert_eq!(receipt["observation"]["exit_code"], 0, "{receipt}");
        assert_eq!(receipt["argv"], json!(argv));
        assert_eq!(receipt["cwd"], json!(root));
        assert_eq!(receipt["source_evidence"]["source_digest"], digest);
        assert_eq!(receipt["source_evidence"]["after_checkout_digest"], digest);
        assert_eq!(receipt["source_evidence"]["cleanup_confirmed"], true);
        assert_eq!(
            receipt["source_evidence"]["dependency_directories_stable"],
            true
        );
        assert_eq!(
            std::fs::read_to_string(project.0.join("lib")).unwrap(),
            "lib"
        );
        assert_eq!(
            receipt["source_evidence"]["installed_dependency_paths"],
            json!(["backend/node_modules"])
        );
        let cwd = Path::new(
            receipt["source_evidence"]["execution_cwd"]
                .as_str()
                .unwrap(),
        );
        assert!(!cwd.exists(), "verifier snapshot was not removed");
        assert!(
            !package.join("dist").exists(),
            "verifier wrote in reviewed checkout"
        );
        assert_eq!(
            std::fs::read_to_string(package.join("input.ts")).unwrap(),
            source
        );
        assert_eq!(
            std::fs::read_to_string(dependency.join("index.d.ts")).unwrap(),
            "export const order: number;\n"
        );
        git_cmd(
            &project.0,
            &["worktree", "remove", "--force", root.to_str().unwrap()],
        );
    }

    /// No-paid host check: run the unchanged UI stage through the production
    /// verifier. Supply the observed toolchain HOME without changing test HOME.
    #[tokio::test]
    #[ignore = "requires locked UI dependencies and the real verifier namespace"]
    async fn verifier_node_runs_bounded_ui_stage() {
        let home = PathBuf::from(
            std::env::var_os("CORTEX_VERIFIER_OBSERVED_HOME")
                .expect("set CORTEX_VERIFIER_OBSERVED_HOME to the host toolchain home"),
        );
        let search = crate::tool_path::inherited_with_usual(
            &home,
            &std::env::var_os("PATH").unwrap_or_default(),
            &[],
        )
        .unwrap();
        let environment = BTreeMap::from([
            ("HOME".into(), home.into_os_string()),
            ("PATH".into(), search),
        ]);
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .unwrap();
        verification_preflight_in(
            root.clone(),
            &json!([["node"], ["npm"], ["npx"], ["cargo"]]),
            environment.clone(),
        )
        .await
        .expect("owner tools must be available in the verifier");
        let (_cancel, receiver) = tokio::sync::watch::channel(false);
        let versions = verify_in(
            root.clone(),
            &[
                "/bin/sh".into(),
                "-ec".into(),
                "node --version; npm --version; npx --version".into(),
            ],
            receiver,
            Some(environment.clone()),
        )
        .await
        .unwrap();
        let stdout = versions["observation"]["stdout"].as_str().unwrap();
        assert!(clean_verifier_receipt(&versions, stdout), "{versions}");
        assert_eq!(stdout.lines().count(), 3, "{versions}");
        println!(
            "Verifier Node versions {}: {stdout}",
            versions["tool_call_ref"]
        );

        let argv = ["scripts/cortex-xtask.sh", "test-fast", "--only", "ui"].map(str::to_owned);
        let (_cancel, receiver) = tokio::sync::watch::channel(false);
        verification_preflight_in(root.clone(), &json!([argv]), environment.clone())
            .await
            .unwrap();
        let receipt = verify_in(root.clone(), &argv, receiver, Some(environment))
            .await
            .unwrap();
        let observed = &receipt["observation"];
        assert_eq!(observed["exit_code"], 0, "{receipt}");
        assert_eq!(observed["complete"], true, "{receipt}");
        assert_eq!(observed["output_truncated"], false);
        assert_eq!(observed["failure"], Value::Null);
        assert_eq!(receipt["profile"], "native-readonly-landlock");
        assert_eq!(receipt["argv"], json!(argv));
        assert_eq!(receipt["cwd"], json!(root));

        // Parse the reporter's SGR-coloured summaries without changing the runner
        // or the environment of the command being verified.
        let stdout = observed["stdout"].as_str().unwrap();
        let mut segments = stdout.split('\x1b');
        let mut plain = String::from(segments.next().unwrap_or_default());
        for segment in segments {
            let text = segment
                .strip_prefix('[')
                .and_then(|s| s.split_once('m'))
                .filter(|(params, _)| params.bytes().all(|b| b.is_ascii_digit() || b == b';'))
                .map_or(segment, |(_, text)| text);
            plain.push_str(text);
        }
        assert!(plain.contains("Step 1: ui (") && plain.contains("Step 1: exit=0"));
        for label in ["Test Files", "Tests"] {
            let row = plain
                .lines()
                .find_map(|line| line.trim_start().strip_prefix(label)?.strip_prefix(' '))
                .unwrap_or_else(|| panic!("missing {label} summary"));
            let mut words = row.split_whitespace();
            assert!(words
                .next()
                .and_then(|n| n.parse::<usize>().ok())
                .is_some_and(|n| n > 0));
            assert_eq!(words.next(), Some("passed"), "{label}: {row}");
            println!("{label} {}", row.trim());
        }
        println!(
            "Verifier {}: complete=true exit=0 output_truncated=false; {}",
            receipt["tool_call_ref"],
            plain
                .lines()
                .find(|line| line.starts_with("Step 1: exit=0"))
                .unwrap()
        );
    }

    /// Plan admission and the program probe (`check_preflight` calls the same
    /// `verification_preflight`) refused a program the owner's terminal has, because
    /// the service's session-manager PATH lacks the shell's directories. With the
    /// path read from the owner's login shell, admission accepts it and the final
    /// verifier runs exactly that program.
    #[tokio::test]
    async fn admission_and_the_verifier_use_the_path_read_from_the_owners_shell() {
        use std::os::unix::fs::PermissionsExt;
        let f = Fixture::new();
        if !sandbox_available(&f.0).await {
            eprintln!("skipped: Landlock is unavailable on this host");
            return;
        }
        let s = crate::tool_path::tests::Scratch::new("admission");
        let bin = s.dir("home/.nvm/versions/node/v24.1.0/bin");
        let program = bin.join("cortex-fixture-npm");
        std::fs::write(&program, "#!/bin/sh\necho fixture-npm \"$1\"\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let shell = crate::tool_path::tests::login_shell(
            &s,
            &format!(
                ". /dev/null\necho 'Now using node v24'\nexport PATH={}:$PATH\n",
                bin.display()
            ),
        );
        let home = s.0.join("home");
        let systemd_path = "/usr/local/bin:/usr/bin:/bin";
        let detected = crate::tool_path::detect(
            &shell,
            &home,
            std::ffi::OsStr::new(systemd_path),
            &[],
            Duration::from_secs(5),
        );
        let project = s.dir("project");
        std::fs::write(project.join("file"), "x").unwrap();
        let before: BTreeMap<OsString, OsString> = [
            ("HOME".into(), home.clone().into_os_string()),
            ("PATH".into(), systemd_path.into()),
        ]
        .into();
        let check = json!([["cortex-fixture-npm", "--version"]]);
        let refused = verification_preflight_in(project.clone(), &check, before)
            .await
            .unwrap_err();
        assert_eq!(refused.code(), "verification_executable_unavailable");
        let after: BTreeMap<OsString, OsString> = [
            ("HOME".into(), home.into_os_string()),
            (
                "PATH".into(),
                std::env::join_paths(&detected.directories).unwrap(),
            ),
        ]
        .into();
        verification_preflight_in(project.clone(), &check, after.clone())
            .await
            .expect("the program on the owner's shell path is admitted");
        let (_cancel, receiver) = tokio::sync::watch::channel(false);
        let ran = verify_in(
            project,
            &["cortex-fixture-npm".into(), "--version".into()],
            receiver,
            Some(after),
        )
        .await
        .unwrap();
        assert_eq!(ran["observation"]["exit_code"], 0, "{ran}");
        assert_eq!(ran["observation"]["stdout"], "fixture-npm --version\n");
    }
}
/// Safety bounds for hashing deliverable content. Real projects stay far below them;
/// exceeding any one marks the observation incomplete (no waiver), never a pass.
const FILE_LIMIT: u64 = 4 * 1024 * 1024 * 1024;
const TOTAL_LIMIT: u64 = 8 * 1024 * 1024 * 1024;
const TIME_LIMIT: Duration = Duration::from_secs(300);
const NAME_LIMIT: usize = 100_000;
fn unreadable() -> CoreError {
    CoreError::Refused("project_unobservable_unreadable_content")
}
fn changed() -> CoreError {
    CoreError::Refused("project_unobservable_changed_while_reading")
}
/// What one project path is, observed without ever following a link.
struct Seen {
    kind: u8,
    mode: u32,
    size: u64,
    mtime: (i64, i64),
    target: Vec<u8>,
    file: Option<File>,
}
const MISSING: u8 = 0;
const REGULAR: u8 = 1;
const LINK: u8 = 2;
const DIRECTORY: u8 = 3;
const SPECIAL: u8 = 5;
const THROUGH_LINK: u8 = 6;
fn plain(kind: u8) -> Seen {
    Seen {
        kind,
        mode: 0,
        size: 0,
        mtime: (0, 0),
        target: vec![],
        file: None,
    }
}
fn openat2(dir: i32, name: &std::ffi::CStr, flags: i32, resolve: u64) -> std::io::Result<File> {
    #[repr(C)]
    struct OpenHow {
        flags: u64,
        mode: u64,
        resolve: u64,
    }
    let how = OpenHow {
        flags: flags as u64,
        mode: 0,
        resolve,
    };
    use std::os::fd::FromRawFd;
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            dir,
            name.as_ptr(),
            &how,
            std::mem::size_of::<OpenHow>(),
        )
    };
    if fd < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(unsafe { File::from_raw_fd(fd as i32) })
    }
}
/// Open one snapshot input without resolving a swapped parent or file symlink.
pub(super) fn open_snapshot_path(root: &File, name: &str) -> CoreResult<File> {
    let path = std::ffi::CString::new(name.trim_end_matches('/')).map_err(|_| refused())?;
    Ok(openat2(
        root.as_raw_fd(),
        &path,
        libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
        0x08 | 0x04,
    )?)
}

/// Resolve `name` below `root` (beneath, no symlinks in any parent) and describe
/// the final component without following it. A symlink is recorded by its target
/// string; a directory is a gitlink or nested repository; `open` also opens a
/// regular file for reading.
fn lookup(root: &File, name: &str, open: bool) -> CoreResult<Seen> {
    use std::os::fd::FromRawFd;
    let name = name.trim_end_matches('/');
    let (parent, base) = match name.rsplit_once('/') {
        Some((p, b)) => (Some(p), b),
        None => (None, name),
    };
    let held;
    let dir = match parent {
        Some(p) => {
            let c = std::ffi::CString::new(p).map_err(|_| refused())?;
            match openat2(
                root.as_raw_fd(),
                &c,
                libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
                0x08 | 0x04,
            ) {
                Ok(f) => {
                    held = f;
                    held.as_raw_fd()
                }
                Err(e) => {
                    return match e.raw_os_error() {
                        Some(libc::ENOENT) => Ok(plain(MISSING)),
                        Some(libc::ELOOP | libc::ENOTDIR | libc::EXDEV) => Ok(plain(THROUGH_LINK)),
                        _ => Err(unreadable()),
                    }
                }
            }
        }
        None => root.as_raw_fd(),
    };
    let base = std::ffi::CString::new(base).map_err(|_| refused())?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatat(dir, base.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        return match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::ENOENT) => Ok(plain(MISSING)),
            Some(libc::ENOTDIR) => Ok(plain(THROUGH_LINK)),
            _ => Err(unreadable()),
        };
    }
    let mut seen = Seen {
        kind: SPECIAL,
        mode: st.st_mode,
        size: st.st_size as u64,
        mtime: (st.st_mtime, st.st_mtime_nsec),
        target: vec![],
        file: None,
    };
    match st.st_mode & libc::S_IFMT {
        libc::S_IFLNK => {
            let mut buffer = vec![0u8; 8192];
            let n = unsafe {
                libc::readlinkat(dir, base.as_ptr(), buffer.as_mut_ptr().cast(), buffer.len())
            };
            if n < 0 || n as usize >= buffer.len() {
                return Err(unreadable());
            }
            buffer.truncate(n as usize);
            seen.kind = LINK;
            seen.target = buffer;
        }
        libc::S_IFDIR => seen.kind = DIRECTORY,
        libc::S_IFREG => {
            seen.kind = REGULAR;
            if open {
                let fd = unsafe {
                    libc::openat(
                        dir,
                        base.as_ptr(),
                        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
                    )
                };
                if fd < 0 {
                    return Err(match std::io::Error::last_os_error().raw_os_error() {
                        Some(libc::ENOENT | libc::ELOOP) => changed(),
                        _ => unreadable(),
                    });
                }
                seen.file = Some(unsafe { File::from_raw_fd(fd) });
            }
        }
        _ => {}
    }
    Ok(seen)
}
fn feed(h: &mut sha2::Sha256, bytes: &[u8]) {
    use sha2::Digest;
    h.update((bytes.len() as u64).to_be_bytes());
    h.update(bytes);
}
fn hex(h: sha2::Sha256) -> String {
    use sha2::Digest;
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}
// Hash the exact bytes already opened by the no-follow observer as a Git blob;
// unlike Git's working-tree comparison this runs no filters or normalization.
enum GitBlob {
    Sha1(sha1_smol::Sha1),
    Sha256(sha2::Sha256),
}

impl GitBlob {
    fn new(oid_len: usize, size: u64) -> Self {
        use sha2::Digest;
        let mut hash = if oid_len == 64 {
            Self::Sha256(sha2::Sha256::new())
        } else {
            Self::Sha1(sha1_smol::Sha1::new())
        };
        hash.update(format!("blob {size}\0").as_bytes());
        hash
    }

    fn update(&mut self, bytes: &[u8]) {
        use sha2::Digest;
        match self {
            Self::Sha1(hash) => hash.update(bytes),
            Self::Sha256(hash) => hash.update(bytes),
        }
    }

    fn finish(self) -> String {
        match self {
            Self::Sha1(hash) => hash.digest().to_string(),
            Self::Sha256(hash) => hex(hash),
        }
    }
}

fn checked_name(name: &[u8]) -> CoreResult<&str> {
    let name =
        std::str::from_utf8(name).map_err(|_| CoreError::Refused("project_unobservable_path"))?;
    if name
        .split('/')
        .any(|c| ["..", ".cortex", ".cortex-dev", ".git"].contains(&c))
        || name.starts_with('/')
    {
        return Err(CoreError::Refused("project_unobservable_path"));
    }
    Ok(name)
}
#[cfg(test)]
fn tree_within(
    root: &Path,
    paths: &[u8],
    index: &[u8],
    head: Option<&[u8]>,
    heads: &std::collections::BTreeMap<String, String>,
    limits: (u64, u64, Duration),
) -> CoreResult<(String, Flags)> {
    tree_collect(root, paths, index, head, heads, limits, None)
}
#[cfg(test)]
fn tree_collect(
    root: &Path,
    paths: &[u8],
    index: &[u8],
    head: Option<&[u8]>,
    heads: &std::collections::BTreeMap<String, String>,
    limits: (u64, u64, Duration),
    manifest: Option<&mut std::collections::BTreeMap<String, String>>,
) -> CoreResult<(String, Flags)> {
    tree_collect_in(
        root, paths, index, head, heads, limits, manifest, None, None, None,
    )
}
/// `tree_collect` whose empty-directory walk skips the `pruned` ignored directories.
#[allow(clippy::too_many_arguments)]
fn tree_collect_in(
    root: &Path,
    paths: &[u8],
    index: &[u8],
    head: Option<&[u8]>,
    heads: &std::collections::BTreeMap<String, String>,
    (file_limit, total_limit, time_limit): (u64, u64, Duration),
    mut manifest: Option<&mut std::collections::BTreeMap<String, String>>,
    mut raw_manifest: Option<&mut std::collections::BTreeMap<String, String>>,
    pruned: Option<&BTreeSet<Vec<u8>>>,
    git_oid_len: Option<usize>,
) -> CoreResult<(String, Flags)> {
    use sha2::Digest;
    let mut flags = Flags::default();
    let mut h = sha2::Sha256::new();
    feed(&mut h, index);
    feed(&mut h, head.unwrap_or(b"unborn"));
    let names = paths
        .split(|c| *c == 0)
        .filter(|p| !p.is_empty())
        .collect::<BTreeSet<_>>();
    if names.len() > NAME_LIMIT {
        return Err(CoreError::Refused("project_unobservable_too_many_paths"));
    }
    // Empty directories are a walk of their own (see below): it runs while the files are hashed.
    std::thread::scope(|scope| {
        let walk = scope.spawn(|| empty_directories(root, pruned));
        let dir = File::open(root)?;
        let started = std::time::Instant::now();
        let mut hashed = 0u64;
        for name in names {
            let name = checked_name(name)?;
            let mut seen = lookup(&dir, name, true)?;
            feed(&mut h, name.as_bytes());
            h.update([seen.kind]);
            // Per-file identity for change attribution (a content hash when streamed).
            let mut entry = sha2::Sha256::new();
            entry.update([seen.kind]);
            entry.update(seen.mode.to_be_bytes());
            match seen.kind {
                REGULAR => {
                    let mut file = seen.file.take().unwrap();
                    let before = file.metadata()?;
                    h.update((seen.mode & 0o7777).to_be_bytes());
                    h.update(before.len().to_be_bytes());
                    if before.len() <= file_limit
                        && hashed + before.len() <= total_limit
                        && started.elapsed() <= time_limit
                    {
                        let mut buffer = vec![0u8; 64 * 1024];
                        let mut raw_entry = raw_manifest
                            .as_ref()
                            .filter(|_| git_oid_len.is_none())
                            .map(|_| sha2::Sha256::new());
                        let mut git_entry = git_oid_len.map(|len| GitBlob::new(len, before.len()));
                        let mut read = 0u64;
                        loop {
                            let n = file.read(&mut buffer).map_err(|_| unreadable())?;
                            if n == 0 {
                                break;
                            }
                            read += n as u64;
                            if read > before.len() {
                                return Err(changed());
                            }
                            h.update(&buffer[..n]);
                            entry.update(&buffer[..n]);
                            if let Some(raw_entry) = raw_entry.as_mut() {
                                raw_entry.update(&buffer[..n]);
                            }
                            if let Some(git_entry) = git_entry.as_mut() {
                                git_entry.update(&buffer[..n]);
                            }
                        }
                        let after = file.metadata()?;
                        if read != before.len()
                            || before.modified()? != after.modified()?
                            || (git_oid_len.is_some()
                                && (before.ctime(), before.ctime_nsec())
                                    != (after.ctime(), after.ctime_nsec()))
                        {
                            return Err(changed());
                        }
                        hashed += read;
                        h.update(b"content");
                        if let Some(raw) = raw_manifest.as_deref_mut() {
                            if let Some(blob) = git_entry {
                                let mode = if seen.mode & 0o100 == 0 {
                                    "100644"
                                } else {
                                    "100755"
                                };
                                raw.insert(name.to_owned(), format!("{mode} {}", blob.finish()));
                            } else if let Some(raw_entry) = raw_entry {
                                raw.insert(name.to_owned(), hex(raw_entry));
                            }
                        }
                    } else {
                        // Over the limits: size, mtime and mode stand in for the content.
                        // That is metadata only: restoring the mtime defeats it, so no waiver.
                        flags.metadata_only = true;
                        flags.cap_reached = true;
                        flags.incomplete = true;
                        h.update(b"large-file");
                        h.update(seen.mtime.0.to_be_bytes());
                        h.update(seen.mtime.1.to_be_bytes());
                    }
                }
                LINK => {
                    feed(&mut h, &seen.target);
                    entry.update(&seen.target);
                    if let (Some(len), Some(raw)) = (git_oid_len, raw_manifest.as_deref_mut()) {
                        let mut blob = GitBlob::new(len, seen.target.len() as u64);
                        blob.update(&seen.target);
                        raw.insert(name.to_owned(), format!("120000 {}", blob.finish()));
                    }
                }
                DIRECTORY => {
                    let nested = heads
                        .get(name.trim_end_matches('/'))
                        .map(String::as_bytes)
                        .unwrap_or(b"no-checkout");
                    feed(&mut h, nested);
                    entry.update(nested);
                }
                SPECIAL => {
                    // A fifo, socket or device has no content to hash: deny the waiver.
                    flags.metadata_only = true;
                    flags.incomplete = true;
                    h.update(seen.mode.to_be_bytes())
                }
                _ => {}
            }
            // A pre-commit index can still list a deleted path. It is already
            // absent from the working tree and won't be listed after committing.
            if git_oid_len.is_none() || seen.kind != MISSING {
                if let Some(m) = manifest.as_deref_mut() {
                    m.insert(name.to_owned(), hex(entry));
                }
            }
        }
        // Git does not track empty directories; creating or removing one is a project change.
        let (empty, complete) = walk.join().map_err(|_| unreadable())?;
        flags.incomplete |= !complete;
        if !complete {
            // An incomplete walk (over `WALK_LIMIT` entries, or an unreadable directory)
            // observed nothing reliable: this digest is unique to this observation, so it
            // never compares as unchanged with another one.
            static UNOBSERVED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            h.update(b"empty-directories-unobserved");
            h.update(std::process::id().to_be_bytes());
            h.update(
                UNOBSERVED
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    .to_be_bytes(),
            );
            h.update(format!("{:?}", std::time::SystemTime::now()).as_bytes());
        }
        h.update(b"empty-directories");
        for name in empty {
            feed(&mut h, &name);
            if let Some(m) = manifest.as_deref_mut() {
                m.insert(
                    format!("{}/", String::from_utf8_lossy(&name)),
                    "empty".to_owned(),
                );
            }
        }
        Ok((hex(h), flags))
    })
}
const WALK_LIMIT: usize = 300_000;
/// Paths of directories with no entries, outside the private stores and nested
/// repositories (those are observed by their own pass). `false` when the walk could
/// not be completed.
///
/// A large folder (a dependency folder alone can hold most of a project's entries) is
/// walked by several threads. A complete walk has one answer whatever the order; an
/// incomplete one (an unreadable directory) is the ordered walk's, which is then made
/// and returned. A walk over `WALK_LIMIT` entries is incomplete with no directories
/// named, whichever walk meets the bound: it is never walked a second time.
///
/// `pruned` directories (wholly Git-ignored ones, relative to `root`) are not entered:
/// ignored content is not deliverable, and a dependency or build folder can hold most
/// of a project's entries.
fn empty_directories(root: &Path, pruned: Option<&BTreeSet<Vec<u8>>>) -> (BTreeSet<Vec<u8>>, bool) {
    match empty_directories_parallel(root, WALKERS, pruned) {
        Ok(found) => (found, true),
        Err(true) => (BTreeSet::new(), false),
        Err(false) => empty_directories_ordered(root, pruned),
    }
}
/// Threads of one parallel empty-directory walk.
const WALKERS: usize = 8;
/// The entries `empty_directories_ordered` visits, read by `threads` threads at once.
/// `Err(true)` when they exceed `WALK_LIMIT`, `Err(false)` when the walk is otherwise
/// incomplete.
fn empty_directories_parallel(
    root: &Path,
    threads: usize,
    pruned: Option<&BTreeSet<Vec<u8>>>,
) -> Result<BTreeSet<Vec<u8>>, bool> {
    use std::os::unix::ffi::OsStrExt;
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Condvar, Mutex,
    };
    type Job = (std::path::PathBuf, Vec<u8>);
    // Directories waiting to be read, and how many are being read right now.
    let queue: Mutex<(Vec<Job>, usize)> = Mutex::new((vec![(root.to_owned(), Vec::new())], 0));
    let ready = Condvar::new();
    let seen = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let over = AtomicBool::new(false);
    let found = Mutex::new(BTreeSet::new());
    // Set under the queue lock, so a walker about to wait always sees it or is woken.
    let fail = || {
        let _queue = queue.lock();
        failed.store(true, Ordering::SeqCst);
        ready.notify_all();
    };
    // The next directory to read; None once none is left or the walk failed.
    let next = || -> Option<Job> {
        let mut q = queue.lock().ok()?;
        loop {
            if failed.load(Ordering::SeqCst) {
                return None;
            }
            if let Some(job) = q.0.pop() {
                q.1 += 1;
                return Some(job);
            }
            if q.1 == 0 {
                return None;
            }
            q = ready.wait(q).ok()?;
        }
    };
    // One read directory's subdirectories join the queue.
    let done = |children: Vec<Job>| match queue.lock() {
        Ok(mut q) => {
            q.0.extend(children);
            q.1 -= 1;
            ready.notify_all();
        }
        Err(_) => {
            failed.store(true, Ordering::SeqCst);
            ready.notify_all();
        }
    };
    std::thread::scope(|scope| {
        for _ in 0..threads.max(1) {
            scope.spawn(|| {
                let mut empty = Vec::new();
                while let Some((dir, rel)) = next() {
                    let mut children = Vec::new();
                    let read = (|| -> Option<bool> {
                        let mut any = false;
                        for entry in std::fs::read_dir(&dir).ok()? {
                            let entry = entry.ok()?;
                            any = true;
                            if seen.fetch_add(1, Ordering::SeqCst) >= WALK_LIMIT {
                                over.store(true, Ordering::SeqCst);
                                return None;
                            }
                            let name = entry.file_name();
                            if !entry.file_type().ok()?.is_dir() {
                                continue;
                            }
                            if [".git", ".cortex", ".cortex-dev"]
                                .iter()
                                .any(|n| name.as_bytes() == n.as_bytes())
                                || is_project_scratch(&rel, name.as_bytes())
                            {
                                continue;
                            }
                            let mut child = rel.clone();
                            if !child.is_empty() {
                                child.push(b'/');
                            }
                            child.extend_from_slice(name.as_bytes());
                            if pruned.is_some_and(|p| p.contains(&child)) {
                                continue;
                            }
                            let path = entry.path();
                            // A nested checkout is observed by its own pass.
                            if path.join(".git").symlink_metadata().is_ok() {
                                continue;
                            }
                            children.push((path, child));
                        }
                        Some(any)
                    })();
                    let Some(any) = read else {
                        fail();
                        break;
                    };
                    if !any && !rel.is_empty() {
                        empty.push(rel);
                    }
                    done(children);
                }
                match found.lock() {
                    Ok(mut found) => found.extend(empty),
                    Err(_) => fail(),
                }
            });
        }
    });
    if failed.load(Ordering::SeqCst) {
        return Err(over.load(Ordering::SeqCst));
    }
    found.into_inner().map_err(|_| false)
}
/// The single ordered walk: its result, complete or not, is the observation's
/// (over `WALK_LIMIT`, incomplete with no directories named).
fn empty_directories_ordered(
    root: &Path,
    pruned: Option<&BTreeSet<Vec<u8>>>,
) -> (BTreeSet<Vec<u8>>, bool) {
    use std::os::unix::ffi::OsStrExt;
    let mut found = BTreeSet::new();
    let mut seen = 0usize;
    let mut pending = vec![(root.to_owned(), Vec::<u8>::new())];
    while let Some((dir, rel)) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return (found, false);
        };
        let mut any = false;
        for entry in entries {
            let Ok(entry) = entry else {
                return (found, false);
            };
            any = true;
            seen += 1;
            if seen > WALK_LIMIT {
                return (BTreeSet::new(), false);
            }
            let name = entry.file_name();
            let Ok(kind) = entry.file_type() else {
                return (found, false);
            };
            if !kind.is_dir() {
                continue;
            }
            if [".git", ".cortex", ".cortex-dev"]
                .iter()
                .any(|n| name.as_bytes() == n.as_bytes())
                || is_project_scratch(&rel, name.as_bytes())
            {
                continue;
            }
            let mut child = rel.clone();
            if !child.is_empty() {
                child.push(b'/');
            }
            child.extend_from_slice(name.as_bytes());
            if pruned.is_some_and(|p| p.contains(&child)) {
                continue;
            }
            let path = entry.path();
            // A nested checkout is observed by its own pass.
            if path.join(".git").symlink_metadata().is_ok() {
                continue;
            }
            pending.push((path, child));
        }
        if !any && !rel.is_empty() {
            found.insert(rel);
        }
    }
    (found, true)
}
/// Metadata-only digest of Git-ignored files (type, mode, size, mtime, link target),
/// in byte order of their names. `None` when they cannot be observed (an invalid path,
/// a metadata lookup error, or past `TIME_LIMIT`); a review waiver then cannot be granted.
/// Ignored files are not deliverable content, so this never makes the deliverable
/// observation incomplete.
///
/// Git lists them already sorted, so the digest is computed over its listing as it
/// stands, without collecting the names; a listing in any other order (or with a
/// repeat) is sorted once, so the same files always give the same digest. An entry
/// that vanished since the listing is recorded as missing. Names inside the private
/// stores or repository metadata are skipped, as everywhere else.
fn ignored_tree(root: &Path, listing: &[u8]) -> Option<String> {
    ignored_tree_within(root, listing, TIME_LIMIT)
}
fn ignored_tree_within(root: &Path, listing: &[u8], time_limit: Duration) -> Option<String> {
    let names = || listing.split(|c| *c == 0).filter(|p| !p.is_empty());
    let mut previous: Option<&[u8]> = None;
    let sorted = names().all(|name| {
        let ordered = previous.is_none_or(|p| p < name);
        previous = Some(name);
        ordered
    });
    let dir = File::open(root).ok()?;
    let started = std::time::Instant::now();
    let mut h = <sha2::Sha256 as sha2::Digest>::new();
    if sorted {
        for name in names() {
            ignored_entry(&mut h, &dir, name, started, time_limit)?;
        }
    } else {
        let mut all: Vec<&[u8]> = names().collect();
        all.sort_unstable();
        all.dedup();
        for name in all {
            ignored_entry(&mut h, &dir, name, started, time_limit)?;
        }
    }
    Some(hex(h))
}
fn ignored_entry(
    h: &mut sha2::Sha256,
    dir: &File,
    name: &[u8],
    started: std::time::Instant,
    time_limit: Duration,
) -> Option<()> {
    use sha2::Digest;
    if started.elapsed() >= time_limit {
        return None;
    }
    let name = std::str::from_utf8(name).ok()?;
    if name.starts_with('/') || name.split('/').any(|c| c == "..") {
        return None;
    }
    if name
        .split('/')
        .any(|c| [".cortex", ".cortex-dev", ".git"].contains(&c))
        || name.split('/').next() == Some(cortex_core::project_tmp::DIRECTORY)
    {
        return Some(());
    }
    let seen = lookup(dir, name, false).ok()?;
    feed(h, name.as_bytes());
    h.update([seen.kind]);
    h.update(seen.mode.to_be_bytes());
    h.update(seen.size.to_be_bytes());
    h.update(seen.mtime.0.to_be_bytes());
    h.update(seen.mtime.1.to_be_bytes());
    feed(h, &seen.target);
    Some(())
}
