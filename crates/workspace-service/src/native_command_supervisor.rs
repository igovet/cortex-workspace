//! Private per-command supervisor. Only the inherited pipe can authorize launch;
//! restart observers read its durable status; they never execute the payload.
use crate::native_command_sandbox::{Profile, Sandbox, CODEX_SCRATCH, WORKTREE_READ_ONLY};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs::{File, OpenOptions},
    io::{self, BufRead, Read, Write},
    os::unix::{fs::OpenOptionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

pub const MODE: &str = "--native-command-supervisor";
pub(super) const AUTHORITY_HEARTBEAT: u8 = b'+';

/// A stop is a terminal failure, never proof that the payload had no effects.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(super) enum StopReason {
    OwnerStopped,
    RuntimeStopped,
    AuthorityChanged,
    ExecutionPolicyChanged,
    AuthorityLeaseLost,
    StopOriginUnknown,
}

impl StopReason {
    pub(super) fn code(self) -> &'static str {
        match self {
            Self::OwnerStopped => "owner_stopped",
            Self::RuntimeStopped => "runtime_stopped",
            Self::AuthorityChanged => "authority_changed",
            Self::ExecutionPolicyChanged => "execution_policy_changed",
            Self::AuthorityLeaseLost => "authority_lease_lost",
            Self::StopOriginUnknown => "stop_origin_unknown",
        }
    }

    pub(super) fn revoked(error: &cortex_core::CoreError) -> Self {
        match error.code() {
            "access_changed" | "access_mode_changed" => Self::ExecutionPolicyChanged,
            _ => Self::AuthorityChanged,
        }
    }
}

/// An empty legacy marker still stops its launch. Only a complete, matching
/// private record can attribute the stop to a particular source.
pub(super) fn stop_reason(path: &Path, reference: &str, owner: &Value) -> Option<StopReason> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Marker {
        reference: String,
        supervisor: Value,
        reason: StopReason,
    }
    let metadata = match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        other => other.ok(),
    };
    let marker = metadata
        .filter(|m| m.is_file() && m.len() <= 4096)
        .and_then(|_| private(path).ok())
        .and_then(|file| serde_json::from_reader::<_, Marker>(file.take(4097)).ok())
        .filter(|m| m.reference == reference && m.supervisor == *owner);
    Some(marker.map_or(StopReason::StopOriginUnknown, |m| m.reason))
}

fn live_profile(name: &str) -> io::Result<Profile> {
    match name {
        "read_only" => Ok(Profile::ReadOnly),
        "guarded" => Ok(Profile::Guarded),
        "development" => Ok(Profile::Development),
        "auto" => Ok(Profile::Auto),
        _ => Err(io::Error::other("command_profile_invalid")),
    }
}

// A worker can invoke Cargo through a shell or a project wrapper. Keep both
// Cargo output trees in this launch's existing scratch grant in either case.
fn private_cargo_output(command: &mut Command, profile: &str, scratch: &Path) {
    if matches!(profile, "read_only" | CODEX_SCRATCH | WORKTREE_READ_ONLY) {
        let target = scratch.join("target");
        command
            .env("CARGO_TARGET_DIR", &target)
            .env("CARGO_BUILD_BUILD_DIR", &target)
            .env("CARGO_INCREMENTAL", "0");
    }
}

const AUTHORITY_LEASE: Duration = Duration::from_secs(2);

/// Probe the real command preparations from process-level integration fixtures
/// without compiling a second copy of the authorization and sandbox modules.
#[doc(hidden)]
pub fn observe_command_view(root: &Path, profile: &str) -> io::Result<()> {
    let profile = live_profile(profile)?;
    let writes = if profile == Profile::ReadOnly {
        Vec::new()
    } else {
        vec![root.to_path_buf()]
    };
    Sandbox::prepare(root, profile, &writes, &[], false)?;
    Ok(())
}
#[derive(Serialize, Deserialize)]
pub(crate) struct Spec {
    pub root: PathBuf,
    pub cwd: PathBuf,
    pub argv: Vec<String>,
    pub profile: String,
    /// Auto access: the development view with a writable `.cortex`, minus the live store files.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout: Option<Value>,
    pub writes: Vec<PathBuf>,
    pub protected: Vec<PathBuf>,
    /// The service's index of the checkout's secret files for a read-only or
    /// Guarded command (`native_sandbox::indexed_project_secrets`), so that this
    /// preparation never walks the project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secrets: Option<Vec<PathBuf>>,
    pub output: PathBuf,
    pub status: PathBuf,
    pub stop: PathBuf,
    pub reference: String,
    pub timeout: u64,
    /// Initial boot-time deadline. Only the trusted release pipe can update it after parking.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_deadline_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outside: Option<OutsideSpec>,
}
#[derive(Serialize, Deserialize)]
pub(crate) struct OutsideSpec {
    #[serde(default)]
    pub work_set: Option<Vec<String>>,
    pub wait_supported: bool,
    pub late: PathBuf,
    pub scratch: Option<PathBuf>,
    /// Build-cache variables for a command in an isolated copy (see `cortex_core::build_cache`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub build_env: Vec<(String, std::ffi::OsString)>,
}
pub(crate) fn identity(pid: u32) -> Option<Value> {
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields: Vec<_> = stat.rsplit_once(") ")?.1.split_whitespace().collect();
    if matches!(*fields.first()?, "Z" | "X") {
        return None;
    }
    Some(
        json!({"pid":pid,"boot_id":boot.trim(),"start_ticks":fields.get(19)?.parse::<u64>().ok()?}),
    )
}
fn private(path: &Path) -> io::Result<File> {
    cortex_core::store::locks::open_private(path, false, false)
        .map_err(|_| io::Error::other("command_handle_file_invalid"))
}
pub(crate) fn status(path: &Path) -> io::Result<Value> {
    let mut bytes = Vec::new();
    private(path)?.take(16385).read_to_end(&mut bytes)?;
    if bytes.len() > 16384 {
        return Err(io::Error::other("command_status_oversized"));
    }
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}
pub(super) fn publish(path: &Path, value: &Value) -> io::Result<()> {
    let temp = path.with_extension("pending");
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temp)?;
    serde_json::to_writer(&mut f, value)?;
    f.sync_all()?;
    std::fs::rename(temp, path)?;
    File::open(path.parent().unwrap())?.sync_all()
}
/// The fixed reason code of a failed sandbox preparation: the sandbox's own
/// `native_command_sandbox_unavailable: <reason>` code, or the I/O error class.
pub(crate) fn preparation_cause(e: &io::Error) -> String {
    let text = e.to_string();
    match text.strip_prefix("native_command_sandbox_unavailable: ") {
        Some(reason)
            if !reason.is_empty()
                && reason.len() <= 64
                && reason.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') =>
        {
            format!("sandbox_unavailable:{reason}")
        }
        _ if text == "command_launch_not_authorized" => "launch_not_authorized".into(),
        _ => format!("preparation_io_{:?}", e.kind()),
    }
}
/// A supervisor can already be prepared when the service parks its request
/// or pauses its admission budget. Send the actual absolute deadline at release.
pub(super) fn release_message(wire: Option<&cortex_engine::broker::CommandRequest>) -> String {
    match wire {
        Some(request) if request.parked() => format!("go {}\n", request.deadline()),
        _ => "go\n".to_owned(),
    }
}

fn handshake(input: &mut impl BufRead, message: Value) -> io::Result<()> {
    release_handshake(input, message, None).map(|_| ())
}

pub(super) fn release_handshake(
    input: &mut impl BufRead,
    message: Value,
    initial: Option<u64>,
) -> io::Result<Option<u64>> {
    let mut out = io::stdout().lock();
    writeln!(out, "{message}")?;
    out.flush()?;
    let mut answer = String::new();
    input.take(128).read_line(&mut answer)?;
    if answer == "go\n" {
        return Ok(initial);
    }
    if initial.is_some() {
        if let Some(deadline) = answer
            .strip_prefix("go ")
            .and_then(|s| s.strip_suffix('\n'))
            .and_then(|s| s.parse::<u64>().ok())
        {
            return Ok(Some(deadline));
        }
    }
    Err(io::Error::other("command_launch_not_authorized"))
}
// Check the marker again on lease loss. A monitor publishes its marker before
// closing the pipe, possibly between our first marker check and poll().
fn running_stop(
    marker: impl Fn() -> Option<StopReason>,
    lease: bool,
    input: &mut io::BufReader<impl Read>,
    renewed: &mut Instant,
) -> Option<StopReason> {
    marker().or_else(|| {
        if lease && !scope_alive(input, renewed) {
            Some(marker().unwrap_or(StopReason::AuthorityLeaseLost))
        } else {
            None
        }
    })
}

// Stop when the service disappears or stops confirming live authority.
fn scope_alive(input: &mut io::BufReader<impl Read>, renewed: &mut Instant) -> bool {
    if renewed.elapsed() >= AUTHORITY_LEASE {
        return false;
    }
    let mut pipe = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    };
    let ready = unsafe { libc::poll(&mut pipe, 1, 0) };
    if ready < 0 || pipe.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
        return false;
    }
    if ready != 0 || !input.buffer().is_empty() {
        let Ok(pending) = input.fill_buf() else {
            return false;
        };
        if pending.is_empty() || pending.iter().any(|b| *b != AUTHORITY_HEARTBEAT) {
            return false;
        }
        let consumed = pending.len();
        input.consume(consumed);
        *renewed = Instant::now();
    }
    true
}
fn drain(
    mut pipe: impl Read + std::os::fd::AsRawFd + Send + 'static,
    file: Arc<Mutex<File>>,
    stop: Arc<AtomicBool>,
) -> std::thread::JoinHandle<io::Result<()>> {
    std::thread::spawn(move || {
        let flags = unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_GETFL) };
        if flags < 0
            || unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut bytes = [0; 8192];
        loop {
            if stop.load(Ordering::Acquire) {
                return Err(io::Error::other("output_incomplete"));
            }
            match pipe.read(&mut bytes) {
                Ok(0) => return Ok(()),
                Ok(n) => file.lock().unwrap().write_all(&bytes[..n])?,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if stop.load(Ordering::Acquire) {
                        return Err(io::Error::other("output_incomplete"));
                    }
                    // Wake on data or hangup at once; the stop flag is still seen within 10 ms.
                    let mut ready = libc::pollfd {
                        fd: pipe.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    unsafe { libc::poll(&mut ready, 1, 10) };
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    })
}
/// Waits up to `timeout` for the process `pid` to exit (a pidfd becomes readable when
/// it does, without reaping it), so an exit is seen at once instead of at the next
/// poll tick. Without pidfd support it sleeps the whole interval, as the old poll did.
pub(super) struct ExitWatch(Option<std::os::fd::OwnedFd>);
impl ExitWatch {
    pub(super) fn new(pid: u32) -> Self {
        use std::os::fd::FromRawFd;
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
        Self((fd >= 0).then(|| unsafe { std::os::fd::OwnedFd::from_raw_fd(fd as i32) }))
    }
    pub(super) fn wait(&self, timeout: Duration) {
        use std::os::fd::AsRawFd;
        match &self.0 {
            Some(fd) => {
                let mut ready = libc::pollfd {
                    fd: fd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                unsafe { libc::poll(&mut ready, 1, timeout.as_millis() as i32) };
            }
            None => std::thread::sleep(timeout),
        }
    }
}
/// Called just before exec, after the last launch gate and sandbox preparation.
pub(super) fn check_launch_deadline(deadline: Option<u64>) -> io::Result<()> {
    if cortex_engine::broker::launch_deadline_expired(deadline) {
        Err(io::Error::from_raw_os_error(libc::ETIME))
    } else {
        Ok(())
    }
}

/// Trusted binary entry, not an MCP/API operation. Configuration and each
/// preparation mutation require the live inherited authority pipe.
pub fn run() -> io::Result<()> {
    let mut input = io::BufReader::new(io::stdin().lock());
    let mut bytes = Vec::new();
    input
        .by_ref()
        .take(1024 * 1024 + 1)
        .read_until(b'\n', &mut bytes)?;
    if bytes.len() > 1024 * 1024 {
        return Err(io::Error::other("command_spec_oversized"));
    }
    let spec: Spec = serde_json::from_slice(&bytes)?;
    if let Some(outside) = &spec.outside {
        return crate::native_commands::supervise_outside(&spec, outside, &mut input);
    }
    let scoped = spec.profile == CODEX_SCRATCH;
    let lease = scoped || spec.profile == WORKTREE_READ_ONLY;
    let mut timings = std::collections::BTreeMap::new();
    let prepared = if scoped {
        if !spec.writes.is_empty() || !spec.cwd.starts_with(&spec.root) {
            return Err(io::Error::other("invalid_scoped_command_spec"));
        }
        handshake(&mut input, json!({"authorize":true}))?;
        Sandbox::prepare_scoped(&spec.root, &spec.protected)
    } else if spec.profile == WORKTREE_READ_ONLY {
        let logical = spec
            .checkout
            .as_ref()
            .and_then(|v| v["logical"].as_str())
            .map(Path::new)
            .ok_or_else(|| io::Error::other("invalid_worktree_command_spec"))?;
        if !spec.writes.is_empty()
            || !spec.cwd.starts_with(&spec.root)
            || spec
                .checkout
                .as_ref()
                .and_then(|v| v["root"].as_str())
                .map(Path::new)
                != Some(spec.root.as_path())
        {
            return Err(io::Error::other("invalid_worktree_command_spec"));
        }
        handshake(&mut input, json!({"authorize":true}))?;
        Sandbox::prepare_worktree(&spec.root, logical, &spec.protected)
    } else {
        let profile = match live_profile(&spec.profile)? {
            Profile::Development if spec.auto => Profile::Auto,
            p => p,
        };
        Sandbox::prepare_authorized(
            &spec.root,
            profile,
            &spec.writes,
            &spec.protected,
            spec.secrets.as_deref(),
            &mut || handshake(&mut input, json!({"authorize":true})),
            &mut timings,
        )
    };
    let sandbox = match prepared {
        Ok(sandbox) => sandbox,
        Err(e) => {
            // Tell the service why nothing will launch: a fixed reason code and the
            // stage timings (numbers), never a path, an argument or host output.
            let mut out = io::stdout().lock();
            let _ = writeln!(
                out,
                "{}",
                json!({"failed":preparation_cause(&e),"timings":timings})
            );
            let _ = out.flush();
            return Err(e);
        }
    };
    let own = identity(std::process::id())
        .ok_or_else(|| io::Error::other("command_identity_unavailable"))?;
    publish(
        &spec.status,
        &json!({"ref":spec.reference,"supervisor":own,"state":"ready"}),
    )?;
    // The service durably binds this exact supervisor before granting launch.
    let deadline = release_handshake(
        &mut input,
        json!({"ready":own,"timings":timings}),
        spec.launch_deadline_ns,
    )?;
    let launched_at = Instant::now();
    let output = Arc::new(Mutex::new(private(&spec.output)?));
    let mut command: Command = sandbox.command_at(&spec.argv, Some(&spec.cwd))?;
    private_cargo_output(&mut command, &spec.profile, sandbox.scratch());
    command
        .current_dir(&spec.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        // A supervised command never has a terminal: nothing may wait on a pager or a prompt.
        .env("PAGER", "cat")
        .env("GH_PAGER", "cat")
        .env("GIT_PAGER", "cat")
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .env("GIT_TERMINAL_PROMPT", "0");
    // The parent can be scheduled out after authorizing go. Recheck in the
    // forked child after the sandbox's own pre-exec preparation.
    unsafe {
        command.pre_exec(move || check_launch_deadline(deadline));
    }
    let mut failure = None;
    let mut code = None;
    let mut signal = None;
    let mut expired = false;
    match command.spawn() {
        Err(e) if e.raw_os_error() == Some(libc::ETIME) => {
            failure = Some("command_not_started");
            expired = true;
        }
        // The program itself is missing or not executable: report it like a shell does.
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            ) =>
        {
            let message = format!(
                "cortex: execvp {}: {}\n",
                spec.argv[0],
                if e.kind() == io::ErrorKind::NotFound {
                    "No such file or directory"
                } else {
                    "Permission denied"
                }
            );
            output.lock().unwrap().write_all(message.as_bytes())?;
            code = Some(if e.kind() == io::ErrorKind::NotFound {
                127
            } else {
                126
            });
        }
        Err(_) => failure = Some("spawn_failed"),
        Ok(mut child) => {
            let pid = child.id();
            // The payload leads its own process group. Recording it lets a later
            // observer prove the payload gone after this supervisor is lost.
            let _ = publish(
                &spec.status,
                &json!({"ref":spec.reference,"supervisor":own,"state":"ready","group":pid}),
            );
            let stopping = Arc::new(AtomicBool::new(false));
            let out = drain(
                child.stdout.take().unwrap(),
                output.clone(),
                stopping.clone(),
            );
            let err = drain(
                child.stderr.take().unwrap(),
                output.clone(),
                stopping.clone(),
            );
            let deadline = Instant::now() + Duration::from_secs(spec.timeout);
            let mut group_owned = true;
            let mut renewed = launched_at;
            let exit_watch = ExitWatch::new(pid);
            loop {
                // Keep the exited leader unreaped until group cleanup. Its PID
                // cannot be recycled into an unrelated stop target in this gap.
                let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
                let waited = unsafe {
                    libc::waitid(
                        libc::P_PID,
                        pid,
                        info.as_mut_ptr(),
                        libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                    )
                };
                if waited != 0 {
                    if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    failure = Some("wait_failed");
                    group_owned = false;
                    break;
                }
                if unsafe { info.assume_init().si_pid() } != 0 {
                    break;
                }
                if let Some(reason) = running_stop(
                    || stop_reason(&spec.stop, &spec.reference, &own),
                    lease,
                    &mut input,
                    &mut renewed,
                ) {
                    failure = Some(reason.code());
                    break;
                }
                if Instant::now() >= deadline {
                    failure = Some("timeout");
                    break;
                }
                exit_watch.wait(Duration::from_millis(20));
            }
            if group_owned {
                unsafe {
                    libc::kill(-(pid as i32), libc::SIGKILL);
                }
            }
            match child.wait() {
                Ok(status) => {
                    use std::os::unix::process::ExitStatusExt;
                    if failure.is_none() {
                        code = status.code();
                    }
                    signal = status.signal();
                    if failure.is_none() && (signal == Some(libc::SIGKILL) || code != Some(0)) {
                        if let Some(peak) = crate::native_command_scope::oom_killed() {
                            failure = Some("out_of_memory");
                            let _ = output.lock().unwrap().write_all(
                                crate::native_command_scope::oom_message(peak).as_bytes(),
                            );
                        }
                    }
                }
                Err(_) => failure = Some("wait_failed"),
            }
            let until = Instant::now() + Duration::from_secs(2);
            while !(out.is_finished() && err.is_finished()) && Instant::now() < until {
                // The drain threads end as soon as both pipes close: a short tick suffices.
                std::thread::sleep(Duration::from_millis(1));
            }
            stopping.store(true, Ordering::Release);
            let out = out.join();
            let err = err.join();
            if !matches!(out, Ok(Ok(()))) || !matches!(err, Ok(Ok(()))) {
                failure.get_or_insert("output_incomplete");
            }
            if signal.is_some() && failure.is_none() {
                failure = Some("process_signalled");
            }
        }
    }
    drop(sandbox);
    output.lock().unwrap().sync_all()?;
    drop(output);
    let (hash, count) = crate::native_commands::fingerprint(&mut private(&spec.output)?)
        .map_err(|_| io::Error::other("command_output_unavailable"))?;
    let mut status = json!({"ref":spec.reference,"supervisor":own,"state":"finished",
        "exit_code":code,"signal":signal,"failure":failure,"hash":hash,"byte_count":count,
        "process_ms":launched_at.elapsed().as_millis() as u64});
    if expired {
        status["launched"] = json!(false);
        status["cause"] = json!("command_request_expired_before_start");
    }
    publish(&spec.status, &status)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn prepared_supervisor_uses_resumed_deadline_only_on_final_release() {
        let request = cortex_engine::broker::CommandRequest::new(
            tokio::sync::watch::channel(false).1,
            Duration::from_millis(100),
        );
        let initial = Some(request.deadline());
        assert_eq!(release_message(Some(&request)), "go\n");
        assert!(request.park(Duration::from_millis(200)));
        request.set_waiting_for_memory(true);
        tokio::time::sleep(Duration::from_millis(300)).await;
        request.set_waiting_for_memory(false);
        assert!(check_launch_deadline(initial).is_err());
        let reply = release_message(Some(&request));
        let resumed =
            release_handshake(&mut reply.as_bytes(), json!({"ready":true}), initial).unwrap();
        assert_eq!(resumed, Some(request.deadline()));
        check_launch_deadline(resumed).unwrap();
        assert!(handshake(&mut reply.as_bytes(), json!({"authorize":true})).is_err());
        assert!(release_handshake(&mut &b"go 12"[..], json!({"ready":true}), initial).is_err());
    }

    #[test]
    fn only_read_only_commands_get_private_cargo_output() {
        let scratch = Path::new("/project/.tmp/command-one");
        for profile in ["read_only", CODEX_SCRATCH, WORKTREE_READ_ONLY] {
            let mut command = Command::new("bash");
            command.env("CARGO_TARGET_DIR", "/shared");
            private_cargo_output(&mut command, profile, scratch);
            let env: std::collections::BTreeMap<_, _> = command.get_envs().collect();
            for name in ["CARGO_TARGET_DIR", "CARGO_BUILD_BUILD_DIR"] {
                assert_eq!(
                    env[std::ffi::OsStr::new(name)],
                    Some(scratch.join("target").as_os_str())
                );
            }
            assert_eq!(
                env[std::ffi::OsStr::new("CARGO_INCREMENTAL")],
                Some(std::ffi::OsStr::new("0"))
            );
        }
        for profile in ["guarded", "development", "auto"] {
            let mut command = Command::new("bash");
            private_cargo_output(&mut command, profile, scratch);
            assert_eq!(command.get_envs().count(), 0);
        }
    }

    #[test]
    fn lease_expiry_without_a_marker_is_distinct_from_a_requested_stop() {
        let mut expired = Instant::now() - AUTHORITY_LEASE;
        let mut input = io::BufReader::new(io::empty());
        assert_eq!(
            running_stop(|| None, true, &mut input, &mut expired),
            Some(StopReason::AuthorityLeaseLost)
        );
        assert_eq!(running_stop(|| None, false, &mut input, &mut expired), None);
        let seen = std::cell::Cell::new(false);
        assert_eq!(
            running_stop(
                || seen.replace(true).then_some(StopReason::RuntimeStopped),
                true,
                &mut input,
                &mut expired,
            ),
            Some(StopReason::RuntimeStopped)
        );
        assert_eq!(
            StopReason::revoked(&cortex_core::CoreError::Refused("access_changed")),
            StopReason::ExecutionPolicyChanged,
        );
    }
}
