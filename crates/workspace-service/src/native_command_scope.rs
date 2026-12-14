//! Memory isolation for supervised commands. Separate transient user scopes keep
//! substantial payloads out of the controller's systemd unit. Available memory
//! at launch does not make an unisolated payload safe for the rest of its run.
use std::{path::Path, process::Command, sync::OnceLock};

const SYSTEMD_RUN: &str = "/usr/bin/systemd-run";
/// Reclaim pressure starts here: 60% of RAM.
const HIGH_PERCENT: u64 = 60;
/// Hard kill limit for the command alone: 75% of RAM.
const MAX_PERCENT: u64 = 75;
/// Commands yield CPU to the service (default weight 100) and run at nice 10.
const COMMAND_CPU_WEIGHT: u32 = 20;
const COMMAND_NICE: i32 = 10;

pub(crate) fn mem_total() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let kb = text
        .lines()
        .find_map(|l| l.strip_prefix("MemTotal:"))?
        .trim()
        .trim_end_matches("kB")
        .trim()
        .parse::<u64>()
        .ok()?;
    Some(kb * 1024)
}

/// The `systemd-run` arguments (before `--`) for one command scope.
pub(crate) fn scope_args(mem_total: u64, service_unit: Option<&str>) -> Vec<String> {
    let mut args: Vec<String> = [
        "--user",
        "--scope",
        "--collect",
        "--quiet",
        "--expand-environment=no",
        // The supervisor must survive its payload being OOM-killed to report it.
        "-p",
        "OOMPolicy=continue",
    ]
    .map(String::from)
    .to_vec();
    // Under contention the service and the desktop get the CPU before any command.
    args.push("-p".into());
    args.push(format!("CPUWeight={COMMAND_CPU_WEIGHT}"));
    args.push(format!("--nice={COMMAND_NICE}"));
    args.push("-p".into());
    args.push(format!("MemoryHigh={}", mem_total / 100 * HIGH_PERCENT));
    args.push("-p".into());
    args.push(format!("MemoryMax={}", mem_total / 100 * MAX_PERCENT));
    if let Some(unit) = service_unit {
        // Commands still end with the service, as they did inside its cgroup.
        args.push("-p".into());
        args.push(format!("BindsTo={unit}"));
        args.push("-p".into());
        args.push(format!("After={unit}"));
    }
    args
}

pub(crate) fn own_cgroup() -> Option<String> {
    let text = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    text.lines()
        .find_map(|l| l.strip_prefix("0::"))
        .map(str::to_owned)
}

pub(crate) fn service_unit() -> Option<String> {
    let path = own_cgroup()?;
    let leaf = path.rsplit('/').next()?;
    (leaf.ends_with(".service") && !leaf.contains(['\'', ' '])).then(|| leaf.to_owned())
}

const SYSTEMCTL: &str = "/usr/bin/systemctl";

/// Whether `systemctl --user list-jobs` output holds a stop or restart job for `unit`
/// (columns: job id, unit, job type, state).
pub(crate) fn stop_job_listed(listing: &str, unit: &str) -> bool {
    listing.lines().any(|line| {
        let mut columns = line.split_whitespace().skip(1);
        columns.next() == Some(unit) && matches!(columns.next(), Some("stop" | "restart"))
    })
}

/// Whether the user manager has queued a stop (or restart) of the service's own unit.
/// Engines and commands run in sibling scopes bound to the unit (`BindsTo`, `After`),
/// so systemd stops them first, while the service still runs and before it receives its
/// own signal. `false` outside a systemd service or when the manager cannot be asked
/// within two seconds.
pub(crate) async fn service_stop_queued() -> bool {
    let Some(unit) = service_unit() else {
        return false;
    };
    if !Path::new(SYSTEMCTL).exists() || std::env::var_os("XDG_RUNTIME_DIR").is_none() {
        return false;
    }
    let listing = tokio::process::Command::new(SYSTEMCTL)
        .args(["--user", "list-jobs", "--no-legend", "--no-pager", &unit])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(std::time::Duration::from_secs(2), listing).await {
        Ok(Ok(output)) if output.status.success() => {
            stop_job_listed(&String::from_utf8_lossy(&output.stdout), &unit)
        }
        _ => false,
    }
}

pub(crate) const PLACEMENT_UNAVAILABLE: &str = "command_placement_unavailable";

pub(crate) fn controller_group(group: &str) -> Option<&str> {
    std::iter::once(group)
        .chain(group.rmatch_indices('/').map(|(index, _)| &group[..index]))
        .find(|path| path.rsplit('/').next().is_some_and(is_controller_unit))
}

fn is_controller_unit(leaf: &str) -> bool {
    matches!(leaf, "cortex-workspace.service" | "cortex-workspace-dev.service")
}

#[cfg(test)]
tokio::task_local! {
    pub(super) static OUTSIDE_PLACEMENT_FIXTURE: Placement;
}

/// Placement selected once for both admission and the real supervisor spawn.
#[derive(Clone, Debug)]
pub(super) struct Placement {
    scope: Option<(u64, Option<String>)>,
    controller: Option<String>,
    pub(super) group: Option<String>,
}

impl Placement {
    pub(super) fn select(scoped: bool) -> Self {
        Self::select_with(scoped, false)
    }

    pub(super) async fn for_outside(
        scoped: bool,
        substantial: bool,
    ) -> cortex_core::CoreResult<Self> {
        #[cfg(test)]
        if let Ok(placement) = OUTSIDE_PLACEMENT_FIXTURE.try_with(Clone::clone) {
            return Ok(placement);
        }
        tokio::task::spawn_blocking(move || Self::select_with(scoped, substantial))
            .await
            .map_err(|_| cortex_core::CoreError::Refused(PLACEMENT_UNAVAILABLE))
    }

    fn select_with(scoped: bool, substantial: bool) -> Self {
        let own = own_cgroup();
        let controller = own.as_deref().and_then(controller_group).map(str::to_owned);
        if scoped || (substantial && controller.is_some()) {
            if let Some(total) = mem_total() {
                if let Some(parent) = scope_parent(total) {
                    return Self {
                        scope: Some((total, service_unit())),
                        group: parent.clone(),
                        controller,
                    };
                }
            }
        }
        Self {
            scope: None,
            group: own,
            controller,
        }
    }

    /// The caller checks this both before preparing the supervisor and against its
    /// observed cgroup before releasing the payload. A scope under the controller
    /// still dies with it. Headroom and OOM victim preference cannot replace isolation.
    pub(super) fn isolates_controller(&self, prepared: bool, observed: Option<&str>) -> bool {
        let Some(controller) = self.controller.as_deref() else {
            return true;
        };
        self.scope.is_some()
            && (!prepared
                || observed.is_some_and(|group| {
                    group.ends_with(".scope")
                        && !Path::new(group).starts_with(Path::new(controller))
                }))
    }

    #[cfg(test)]
    pub(super) fn fixture(group: Option<&str>, scoped: bool) -> Self {
        Self {
            scope: scoped.then_some((8 << 30, None)),
            controller: group.and_then(controller_group).map(str::to_owned),
            group: group.map(str::to_owned),
        }
    }

    pub(super) fn configured_max(&self) -> Option<u64> {
        self.scope
            .as_ref()
            .map(|(total, _)| total / 100 * MAX_PERCENT)
    }

    pub(super) fn launcher(&self, exe: &Path) -> Command {
        let (memory, unit) = self
            .scope
            .as_ref()
            .map_or((None, None), |(total, unit)| (Some(*total), unit.clone()));
        launcher_with(exe, memory, unit)
    }
}

/// Probe the same properties used to launch. When the scope is supported but
/// its cgroup cannot be read, keep that placement and record the parent as unknown.
/// The user manager (not the service's cgroup path) chooses the default slice.
fn scope_parent(total: u64) -> Option<&'static Option<String>> {
    static AVAILABLE: OnceLock<Option<String>> = OnceLock::new();
    if let Some(parent) = AVAILABLE.get() {
        return Some(parent);
    }
    if !Path::new(SYSTEMD_RUN).exists() || std::env::var_os("XDG_RUNTIME_DIR").is_none() {
        return None;
    }
    let output = Command::new(SYSTEMD_RUN)
        .args(scope_args(total, service_unit().as_deref()))
        .args([
            "--",
            "/bin/sh",
            "-c",
            "cat /proc/self/cgroup 2>/dev/null || true",
        ])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    // A masked unit or unavailable user bus can recover. Cache only success.
    output.status.success().then(|| {
        AVAILABLE.get_or_init(|| {
            let group = parse_group(std::str::from_utf8(&output.stdout).ok()?)?;
            let parent = Path::new(&group).parent()?;
            parent.to_str().map(str::to_owned)
        })
    })
}

fn parse_group(text: &str) -> Option<String> {
    text.lines()
        .find_map(|line| line.strip_prefix("0::"))
        .map(str::to_owned)
}

pub(super) fn observed_group(pid: u32) -> Option<String> {
    parse_group(&std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?)
}

fn launcher_with(exe: &Path, memory: Option<u64>, unit: Option<String>) -> Command {
    let mut command = launcher_inner(exe, memory, unit);
    lower_command_priority(&mut command);
    command
}

/// The supervisor and everything it starts get the idle disk class (inherited across
/// exec), so the service's own store and owner reads, which run at the session default,
/// never queue behind a build or test. The direct fallback also gets nice 10.
fn lower_command_priority(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    const IDLE: libc::c_long = 3 << 13;
    // SAFETY: only async-signal-safe syscalls (ioprio_set, setpriority) between fork and exec.
    unsafe {
        command.pre_exec(|| {
            libc::syscall(libc::SYS_ioprio_set, 1, 0, IDLE);
            libc::setpriority(libc::PRIO_PROCESS, 0, COMMAND_NICE);
            Ok(())
        });
    }
}

fn launcher_inner(exe: &Path, memory: Option<u64>, unit: Option<String>) -> Command {
    match memory {
        Some(total) => {
            let mut command = Command::new(SYSTEMD_RUN);
            command
                .args(scope_args(total, unit.as_deref()))
                .arg("--")
                .arg(exe);
            command
        }
        None => Command::new(exe),
    }
}

/// Normal target for runtime-run verification commands. This is a preference, not
/// a guarantee about which process the kernel will kill.
const CHILD_OOM_SCORE_ADJ: i32 = 800;
const MAX_OOM_SCORE_ADJ: i32 = 1000;

fn child_oom_target(service: i32, child: i32) -> i32 {
    CHILD_OOM_SCORE_ADJ
        .max(service.saturating_add(1).min(MAX_OOM_SCORE_ADJ))
        .max(child)
}

/// Best effort: leave the service unchanged and never lower the child's score.
/// A missing, malformed or unwritable proc entry must not block launch.
pub(crate) fn prefer_as_oom_victim(pid: u32) -> bool {
    let read = |path: &str| {
        std::fs::read_to_string(path)
            .ok()?
            .trim()
            .parse::<i32>()
            .ok()
    };
    let path = format!("/proc/{pid}/oom_score_adj");
    let Some(service) = read("/proc/self/oom_score_adj") else {
        return false;
    };
    let Some(child) = read(&path) else {
        return false;
    };
    apply_oom_target(service, child, |target| {
        std::fs::write(path, target.to_string()).is_ok()
    })
}

fn apply_oom_target(service: i32, child: i32, write: impl FnOnce(i32) -> bool) -> bool {
    let target = child_oom_target(service, child);
    target == child || write(target)
}

/// After a scoped command ends: `Some(peak bytes)` when the kernel OOM-killed a
/// process in this command's own cgroup.
pub(crate) fn oom_killed() -> Option<u64> {
    let dir = Path::new("/sys/fs/cgroup").join(own_cgroup()?.trim_start_matches('/'));
    if !dir.to_string_lossy().contains(".scope") {
        return None;
    }
    let events = std::fs::read_to_string(dir.join("memory.events")).ok()?;
    let kills = events
        .lines()
        .find_map(|l| l.strip_prefix("oom_kill "))?
        .trim()
        .parse::<u64>()
        .ok()?;
    if kills == 0 {
        return None;
    }
    let peak = std::fs::read_to_string(dir.join("memory.peak"))
        .ok()
        .and_then(|t| t.trim().parse::<u64>().ok());
    Some(
        peak.or_else(|| mem_total().map(|t| t / 100 * MAX_PERCENT))
            .unwrap_or(0),
    )
}

pub(crate) fn oom_message(bytes: u64) -> String {
    format!(
        "\nCortex: command out of memory ({:.1} GB); it was stopped alone, the task continues.\n",
        bytes as f64 / 1e9
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_limits_are_generous_and_bound_to_the_service() {
        let args = scope_args(100_000_000_000, Some("cortex-workspace.service")).join(" ");
        assert!(args.contains("--user --scope --collect"));
        assert!(args.contains("--expand-environment=no"));
        assert!(args.contains("MemoryHigh=60000000000"));
        assert!(args.contains("MemoryMax=75000000000"));
        assert!(args.contains("OOMPolicy=continue"));
        assert!(args.contains("CPUWeight=20") && args.contains("--nice=10"));
        assert!(args.contains("BindsTo=cortex-workspace.service"));
        assert!(!scope_args(1 << 30, None).join(" ").contains("BindsTo"));
    }

    #[test]
    fn only_a_queued_stop_or_restart_of_the_own_unit_is_a_service_stop() {
        let unit = "cortex-workspace.service";
        // The shape `systemctl --user list-jobs --no-legend` prints while systemd stops
        // the bound engine scopes before the service itself.
        let stopping = "242432 cortex-workspace.service stop waiting\n\
                        242433 run-p1-i2.scope stop running\n";
        assert!(stop_job_listed(stopping, unit));
        assert!(stop_job_listed(
            "7 cortex-workspace.service restart waiting\n",
            unit
        ));
        assert!(!stop_job_listed(
            "7 cortex-workspace.service start waiting\n",
            unit
        ));
        assert!(!stop_job_listed("8 run-p1-i2.scope stop running\n", unit));
        assert!(!stop_job_listed(
            "9 cortex-workspace-dev.service stop waiting\n",
            unit
        ));
        assert!(!stop_job_listed("", unit));
    }

    #[test]
    fn launcher_wraps_in_a_scope_or_falls_back_to_direct_launch() {
        let exe = Path::new("/usr/bin/cortex-workspace-service");
        let scoped = launcher_with(exe, Some(1 << 33), None);
        assert_eq!(scoped.get_program(), SYSTEMD_RUN);
        let args: Vec<_> = scoped
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args.last().map(String::as_str), exe.to_str());
        assert!(args.iter().any(|a| a == "--"));
        let direct = launcher_with(exe, None, None);
        assert_eq!(direct.get_program(), exe);
        assert_eq!(direct.get_args().count(), 0);
    }

    #[test]
    fn managed_placement_must_be_outside_the_controller_before_payload_release() {
        let controller = "/app.slice/cortex-workspace.service";
        let direct = Placement::fixture(Some(controller), false);
        assert!(!direct.isolates_controller(false, None));

        let scope = Placement::fixture(Some(controller), true);
        assert!(scope.isolates_controller(false, None));
        assert!(!scope.isolates_controller(true, None));
        assert!(!scope.isolates_controller(true, Some(controller)));
        assert!(!scope.isolates_controller(
            true,
            Some("/app.slice/cortex-workspace.service/child.scope"),
        ));
        assert!(scope.isolates_controller(true, Some("/app.slice/run-123.scope")));

        let standalone = Placement::fixture(Some("/session-123.scope"), false);
        assert!(standalone.isolates_controller(false, None));
        assert_eq!(
            controller_group("/app.slice/cortex-workspace-dev.service/sub"),
            Some("/app.slice/cortex-workspace-dev.service")
        );
    }

    #[test]
    fn a_runtime_run_child_is_preferred_as_the_oom_victim() {
        let own_before = std::fs::read_to_string("/proc/self/oom_score_adj").unwrap();
        let mut child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let parent: i32 = own_before.trim().parse().unwrap();
        if std::env::var_os("CORTEX_TEST_OOM_800").is_some() {
            assert_eq!(parent, 800);
        }
        assert!(prefer_as_oom_victim(child.id()));
        let adjust =
            std::fs::read_to_string(format!("/proc/{}/oom_score_adj", child.id())).unwrap();
        assert_eq!(
            adjust.trim().parse::<i32>().unwrap(),
            child_oom_target(parent, parent)
        );
        // The service's own value is untouched.
        let own = std::fs::read_to_string("/proc/self/oom_score_adj").unwrap();
        assert_eq!(own, own_before);
        child.kill().unwrap();
        let _ = child.wait();
        assert!(
            !prefer_as_oom_victim(child.id()),
            "a reaped process is not adjusted"
        );
    }

    #[test]
    fn inherited_800_is_preferred_in_disposable_process() {
        if std::env::var_os("CORTEX_OOM_FIXTURE").is_some() {
            std::fs::write("/proc/self/oom_score_adj", "800").unwrap();
            a_runtime_run_child_is_preferred_as_the_oom_victim();
            return;
        }
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "native_command_scope::tests::inherited_800_is_preferred_in_disposable_process",
            ])
            .env("CORTEX_OOM_FIXTURE", "1")
            .env("CORTEX_TEST_OOM_800", "1")
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn oom_target_respects_inheritance_and_ceiling() {
        assert_eq!(child_oom_target(0, 0), 800);
        assert_eq!(child_oom_target(800, 800), 801);
        assert_eq!(child_oom_target(999, 999), 1000);
        assert_eq!(child_oom_target(1000, 1000), 1000);
        assert_eq!(child_oom_target(0, 900), 900);
        assert!(!apply_oom_target(800, 800, |_| false));
        assert!(apply_oom_target(0, 900, |_| panic!("must not lower score")));
    }

    #[test]
    fn oom_message_names_the_size() {
        assert!(oom_message(14_000_000_000).contains("out of memory (14.0 GB)"));
    }
}
