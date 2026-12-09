//! Budgeted execution scope for runtime-run verification commands.
//!
//! Supervised commands run under `systemd-run --scope` (`native_command_scope`), but a
//! verification child is confined by Landlock in its own `pre_exec` and cannot be
//! wrapped by `systemd-run`. Instead the runtime creates one transient user *slice*
//! per command through the user manager, with `MemoryMax`, `MemoryHigh` and no swap,
//! and the child moves itself into that slice's cgroup in `pre_exec`, through a
//! `cgroup.procs` descriptor the service opened beforehand (a write to an already open
//! descriptor is not subject to the child's Landlock ruleset). Every descendant stays
//! in the slice, so a runaway build is OOM-killed there alone: the service keeps its
//! PID, the command settles with an accurate terminal outcome and the receipt names the
//! out-of-memory stop.
//!
//! The memory handed to all active slices together is bounded (`AGGREGATE_PERCENT` of
//! RAM), which leaves headroom for the control service. A slice is bound to the service
//! unit, is killed and removed when its command ends, is killed by `settle_all` at
//! shutdown, and slices left by a service that was killed are swept at start. Without a
//! usable user manager or delegated cgroup the command runs as before (with the raised
//! `oom_score_adj` of `native_command_scope::prefer_as_oom_victim`).
use std::{
    collections::BTreeSet,
    fs::{File, OpenOptions},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};

const BUSCTL: &str = "/usr/bin/busctl";
const CGROUP_ROOT: &str = "/sys/fs/cgroup";
/// Unit name prefix: `cortexverify<service pid>x<sequence>.slice`. No `-`: that would
/// nest the slice under a parent slice.
const PREFIX: &str = "cortexverify";
/// One command may use at most 70% of RAM before the kernel OOM-kills it.
const PER_COMMAND_PERCENT: u64 = 70;
/// All active verification commands together are budgeted 80% of RAM, so the control
/// service and the desktop always keep a fifth.
const AGGREGATE_PERCENT: u64 = 80;
/// A command is never budgeted less than this share, even when others hold the rest.
const FLOOR_PERCENT: u64 = 10;
/// Reclaim pressure starts at this share of the command's own maximum.
const HIGH_PERCENT_OF_MAX: u64 = 90;
/// Verification commands yield CPU to the service (default weight 100).
const CPU_WEIGHT: u64 = 20;
/// How long the user manager may take to create the cgroup of a requested slice.
const CREATE_WAIT: Duration = Duration::from_secs(3);

struct Ledger {
    reserved: u64,
    active: BTreeSet<PathBuf>,
}

static LEDGER: Mutex<Ledger> = Mutex::new(Ledger {
    reserved: 0,
    active: BTreeSet::new(),
});
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// The memory limit for a new command given the bytes already handed to active ones.
pub(crate) fn plan_limit(total: u64, reserved: u64) -> u64 {
    let per_command = total / 100 * PER_COMMAND_PERCENT;
    let aggregate = total / 100 * AGGREGATE_PERCENT;
    let floor = total / 100 * FLOOR_PERCENT;
    per_command
        .min(aggregate.saturating_sub(reserved))
        .max(floor)
}

/// The cgroup path (relative to the cgroup root) of the user manager that owns the
/// service: the slice is created beside the service's own `app.slice`.
fn manager_cgroup(own: &str) -> Option<String> {
    let mut path = String::new();
    for part in own.split('/').filter(|part| !part.is_empty()) {
        path.push('/');
        path.push_str(part);
        if part.starts_with("user@") && part.ends_with(".service") {
            return Some(path);
        }
    }
    None
}

/// The `busctl` arguments that ask the user manager for the transient slice.
fn start_args(name: &str, limit: u64, unit: Option<&str>) -> Vec<String> {
    let mut properties: Vec<String> = vec![
        "Description".into(),
        "s".into(),
        "Cortex verification command budget".into(),
        "MemoryMax".into(),
        "t".into(),
        limit.to_string(),
        "MemoryHigh".into(),
        "t".into(),
        (limit / 100 * HIGH_PERCENT_OF_MAX).to_string(),
        // Out of memory is settled by the kernel killing inside the slice, never by
        // pushing the command into swap, which would stall the whole machine.
        "MemorySwapMax".into(),
        "t".into(),
        "0".into(),
        "CPUWeight".into(),
        "t".into(),
        CPU_WEIGHT.to_string(),
    ];
    // Description, MemoryMax, MemoryHigh, MemorySwapMax and CPUWeight.
    let mut count = 5;
    if let Some(unit) = unit {
        // The slice ends with the service unit, as the command did inside its cgroup.
        for property in ["BindsTo", "After"] {
            properties.extend([property.into(), "as".into(), "1".into(), unit.to_owned()]);
            count += 1;
        }
    }
    let mut args: Vec<String> = [
        "--user",
        "call",
        "org.freedesktop.systemd1",
        "/org/freedesktop/systemd1",
        "org.freedesktop.systemd1.Manager",
        "StartTransientUnit",
        "ssa(sv)a(sa(sv))",
        name,
        "fail",
    ]
    .map(String::from)
    .to_vec();
    args.push(count.to_string());
    args.extend(properties);
    // No auxiliary units.
    args.push("0".into());
    args
}

/// The service PID encoded in the name of a slice this module created.
fn slice_owner(name: &str) -> Option<u32> {
    let rest = name.strip_prefix(PREFIX)?.strip_suffix(".slice")?;
    let (pid, sequence) = rest.split_once('x')?;
    sequence.parse::<u64>().ok()?;
    pid.parse().ok()
}

/// `true` when the counter of kernel OOM kills in `memory.events` is not zero.
fn oom_kills(events: &str) -> bool {
    events.lines().any(|line| {
        let mut words = line.split_whitespace();
        matches!(
            (words.next(), words.next().and_then(|n| n.parse::<u64>().ok())),
            (Some("oom_kill" | "oom_group_kill"), Some(count)) if count > 0
        )
    })
}

fn quiet(program: &str) -> Command {
    let mut command = Command::new(program);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

fn kill_cgroup(dir: &Path) {
    // `cgroup.kill` (Linux 5.14) kills every process of the cgroup, forked or not.
    let _ = std::fs::write(dir.join("cgroup.kill"), "1");
}

/// The `busctl` arguments that ask the user manager to stop (and so remove) the slice.
/// The same bus connection creates it: `systemctl --user` can fail to find the private
/// manager socket in a service environment where the bus path works.
fn stop_args(name: &str) -> Vec<String> {
    [
        "--user",
        "call",
        "org.freedesktop.systemd1",
        "/org/freedesktop/systemd1",
        "org.freedesktop.systemd1.Manager",
        "StopUnit",
        "ss",
        name,
        "replace",
    ]
    .map(String::from)
    .to_vec()
}

fn stop_unit(name: &str) {
    let _ = quiet(BUSCTL).args(stop_args(name)).status();
}

/// What the kernel recorded for one command's budget.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Outcome {
    /// The kernel OOM-killed a process of this command.
    pub(crate) oom_killed: bool,
    /// The peak memory of the command, when the kernel reports it.
    pub(crate) peak: Option<u64>,
}

/// One command's budgeted slice. Dropping it kills what is left in the slice, removes
/// the slice and returns its memory to the aggregate budget.
pub(crate) struct Budget {
    name: String,
    dir: PathBuf,
    limit: u64,
    procs: Option<File>,
    created: bool,
}

impl Budget {
    /// The memory limit this command was granted.
    pub(crate) fn limit(&self) -> u64 {
        self.limit
    }

    /// Make the child enter the slice before it executes anything. The descriptor was
    /// opened here, so the join also works after the child's Landlock ruleset is entered.
    pub(crate) fn join_on_exec(&self, command: &mut tokio::process::Command) {
        let Some(procs) = &self.procs else { return };
        let fd = procs.as_raw_fd();
        // SAFETY: only `write` runs between fork and exec; `0` moves the writer itself.
        unsafe {
            command.pre_exec(move || {
                libc::write(fd, b"0".as_ptr().cast(), 1);
                Ok(())
            });
        }
    }

    /// The kernel's record for this command so far.
    pub(crate) fn outcome(&self) -> Outcome {
        let oom_killed = std::fs::read_to_string(self.dir.join("memory.events"))
            .is_ok_and(|events| oom_kills(&events));
        let peak = std::fs::read_to_string(self.dir.join("memory.peak"))
            .ok()
            .and_then(|peak| peak.trim().parse().ok());
        Outcome { oom_killed, peak }
    }

    /// Settle the command: read the kernel record, then kill and remove the slice.
    pub(crate) fn finish(self) -> Outcome {
        self.outcome()
    }
}

impl Drop for Budget {
    fn drop(&mut self) {
        if self.created {
            kill_cgroup(&self.dir);
            stop_unit(&self.name);
        }
        if let Ok(mut ledger) = LEDGER.lock() {
            ledger.reserved = ledger.reserved.saturating_sub(self.limit);
            ledger.active.remove(&self.dir);
        }
    }
}

/// A budgeted slice for one verification command, or `None` (the command then runs
/// unbudgeted) when the host offers no user manager, no delegated cgroup or no memory
/// controller. Blocking: call from a blocking context.
pub(crate) fn acquire() -> Option<Budget> {
    let total = crate::native_command_scope::mem_total()?;
    let own = crate::native_command_scope::own_cgroup()?;
    let manager = Path::new(CGROUP_ROOT).join(manager_cgroup(&own)?.trim_start_matches('/'));
    acquire_in(
        total,
        &manager,
        crate::native_command_scope::service_unit().as_deref(),
    )
}

fn acquire_in(total: u64, manager: &Path, unit: Option<&str>) -> Option<Budget> {
    if !Path::new(BUSCTL).exists() || std::env::var_os("XDG_RUNTIME_DIR").is_none() {
        return None;
    }
    let name = format!(
        "{PREFIX}{}x{}.slice",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    );
    let dir = manager.join(&name);
    let limit = {
        let mut ledger = LEDGER.lock().ok()?;
        let limit = plan_limit(total, ledger.reserved);
        ledger.reserved += limit;
        ledger.active.insert(dir.clone());
        limit
    };
    let mut budget = Budget {
        name,
        dir,
        limit,
        procs: None,
        created: false,
    };
    let status = quiet(BUSCTL)
        .args(start_args(&budget.name, limit, unit))
        .status()
        .ok()?;
    if !status.success() {
        return None;
    }
    budget.created = true;
    let started = Instant::now();
    while !budget.dir.join("cgroup.procs").exists() {
        if started.elapsed() > CREATE_WAIT {
            return None;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    // The memory controller must be enabled for the slice, or the limit is not enforced.
    // The manager writes the properties just after it creates the cgroup.
    loop {
        let enforced = std::fs::read_to_string(budget.dir.join("memory.max"))
            .is_ok_and(|max| max.trim().parse::<u64>().is_ok_and(|max| max <= limit));
        if enforced {
            break;
        }
        if started.elapsed() > CREATE_WAIT {
            return None;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    budget.procs = Some(
        OpenOptions::new()
            .write(true)
            .open(budget.dir.join("cgroup.procs"))
            .ok()?,
    );
    Some(budget)
}

/// Kill every command still running in a budgeted slice. Used at shutdown: it is only
/// kernel writes, so it completes at once, before any slower settlement.
pub fn settle_all() -> usize {
    settle_ledger(&LEDGER)
}

fn settle_ledger(ledger: &Mutex<Ledger>) -> usize {
    let dirs: Vec<PathBuf> = ledger
        .lock()
        .map(|ledger| ledger.active.iter().cloned().collect())
        .unwrap_or_default();
    for dir in &dirs {
        kill_cgroup(dir);
    }
    dirs.len()
}

/// Remove slices a service that was killed left behind (its PID no longer exists).
/// Returns how many were removed.
pub fn sweep_stale() -> usize {
    let Some(manager) = crate::native_command_scope::own_cgroup()
        .and_then(|own| manager_cgroup(&own))
        .map(|path| Path::new(CGROUP_ROOT).join(path.trim_start_matches('/')))
    else {
        return 0;
    };
    sweep_in(&manager, |owner| {
        Path::new(&format!("/proc/{owner}")).exists()
    })
}

/// The slices of `manager` whose service is gone (`alive` says whether a PID exists)
/// are killed and stopped.
fn sweep_in(manager: &Path, alive: impl Fn(u32) -> bool) -> usize {
    let Ok(entries) = std::fs::read_dir(manager) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(owner) = slice_owner(&name) else {
            continue;
        };
        if owner == std::process::id() || alive(owner) {
            continue;
        }
        kill_cgroup(&entry.path());
        stop_unit(&name);
        removed += 1;
    }
    removed
}

/// Append the out-of-memory notice to a command's stderr.
pub(crate) fn oom_notice(outcome: Outcome, limit: u64) -> String {
    let bytes = outcome.peak.unwrap_or(limit);
    format!(
        "\nCortex: verification command out of memory ({:.1} GB of a {:.1} GB budget); it was stopped alone and the service kept running.\n",
        bytes as f64 / 1e9,
        limit as f64 / 1e9
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_limit_is_capped_per_command_and_in_total_with_a_floor() {
        let total = 100_000_000_000;
        assert_eq!(plan_limit(total, 0), 70_000_000_000);
        // Another command holds 50 GB: only 30 GB of the 80 GB aggregate remain.
        assert_eq!(plan_limit(total, 50_000_000_000), 30_000_000_000);
        // Nothing left: the floor keeps the command runnable but never larger.
        assert_eq!(plan_limit(total, 80_000_000_000), 10_000_000_000);
        assert_eq!(plan_limit(total, 200_000_000_000), 10_000_000_000);
    }

    #[test]
    fn the_manager_cgroup_is_the_user_manager_that_owns_the_service() {
        assert_eq!(
            manager_cgroup(
                "/user.slice/user-1000.slice/user@1000.service/app.slice/cortex-workspace.service"
            ),
            Some("/user.slice/user-1000.slice/user@1000.service".to_owned())
        );
        assert_eq!(manager_cgroup("/system.slice/cortex.service"), None);
        assert_eq!(manager_cgroup("/"), None);
    }

    #[test]
    fn the_start_request_carries_the_limits_and_the_service_binding() {
        let args = start_args(
            "cortexverify7x1.slice",
            1_000_000,
            Some("cortex-workspace.service"),
        );
        let text = args.join(" ");
        assert!(text.contains("StartTransientUnit ssa(sv)a(sa(sv)) cortexverify7x1.slice fail 7"));
        assert!(text.contains("MemoryMax t 1000000"));
        assert!(text.contains("MemoryHigh t 900000"));
        assert!(text.contains("MemorySwapMax t 0"));
        assert!(text.contains("BindsTo as 1 cortex-workspace.service"));
        assert!(text.contains("After as 1 cortex-workspace.service"));
        assert_eq!(args.last().map(String::as_str), Some("0"));
        let alone = start_args("cortexverify7x2.slice", 1_000_000, None).join(" ");
        assert!(alone.contains("fail 5 ") && !alone.contains("BindsTo"));
    }

    #[test]
    fn only_slices_of_a_dead_service_are_stale() {
        assert_eq!(slice_owner("cortexverify1234x7.slice"), Some(1234));
        assert_eq!(slice_owner("cortexverify1234.slice"), None);
        assert_eq!(slice_owner("cortexverifyabcx7.slice"), None);
        assert_eq!(slice_owner("app.slice"), None);
        assert_eq!(slice_owner("cortexverify12x3.service"), None);
    }

    #[test]
    fn the_stop_request_uses_the_same_bus_as_the_start() {
        let text = stop_args("cortexverify7x1.slice").join(" ");
        assert!(text.starts_with("--user call org.freedesktop.systemd1 "));
        assert!(text.ends_with("StopUnit ss cortexverify7x1.slice replace"));
    }

    #[test]
    fn the_sweep_kills_slices_of_dead_services_only() {
        let root = std::env::temp_dir().join(format!("budget-sweep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let own = format!("{PREFIX}{}x0.slice", std::process::id());
        for name in [
            "cortexverify4000000001x0.slice",
            "cortexverify4000000002x0.slice",
            "app.slice",
            own.as_str(),
        ] {
            std::fs::create_dir_all(root.join(name)).unwrap();
            std::fs::write(root.join(name).join("cgroup.kill"), "").unwrap();
        }
        let removed = sweep_in(&root, |owner| owner == 4_000_000_002);
        assert_eq!(removed, 1);
        let killed = |name: &str| {
            std::fs::read_to_string(root.join(name).join("cgroup.kill")).unwrap() == "1"
        };
        assert!(
            killed("cortexverify4000000001x0.slice"),
            "dead service: killed"
        );
        assert!(
            !killed("cortexverify4000000002x0.slice"),
            "live service: kept"
        );
        assert!(
            !killed("app.slice") && !killed(&own),
            "foreign and own slices: kept"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_oom_kill_is_read_from_the_event_counters() {
        assert!(oom_kills(
            "low 0\nhigh 0\nmax 4\noom 1\noom_kill 1\noom_group_kill 0\n"
        ));
        assert!(!oom_kills(
            "low 0\nhigh 3\nmax 4\noom 0\noom_kill 0\noom_group_kill 0\n"
        ));
        assert!(!oom_kills(""));
    }

    #[test]
    fn the_notice_names_the_peak_and_the_budget() {
        let notice = oom_notice(
            Outcome {
                oom_killed: true,
                peak: Some(14_000_000_000),
            },
            16_000_000_000,
        );
        assert!(
            notice.contains("14.0 GB of a 16.0 GB budget")
                && notice.contains("service kept running")
        );
        assert!(oom_notice(Outcome::default(), 2_000_000_000).contains("2.0 GB of a 2.0 GB budget"));
    }

    /// The ledger is one process-global value: every test below that takes a real budget or
    /// reads the aggregate holds this lock for its whole body, so parallel tests of this module
    /// never see each other's reservations. (`settle_all` kills every active slice, which
    /// would otherwise end another test's command without an out-of-memory stop.)
    static LEDGER_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[test]
    fn shutdown_kills_every_active_slice_of_its_ledger() {
        let dir = std::env::temp_dir().join(format!("budget-settle-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("cgroup.kill"), "").unwrap();
        // A ledger of its own: the shutdown of the global one would end other tests' slices.
        let local = Mutex::new(Ledger {
            reserved: 123,
            active: BTreeSet::from([dir.clone()]),
        });
        assert_eq!(
            settle_ledger(&local),
            1,
            "an active budget is killed at shutdown"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("cgroup.kill")).unwrap(),
            "1"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dropping_a_budget_returns_its_memory_to_the_aggregate() {
        let _serial = LEDGER_TESTS.blocking_lock();
        let dir = std::env::temp_dir().join(format!("budget-ledger-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("cgroup.kill"), "").unwrap();
        let before = LEDGER.lock().unwrap().reserved;
        {
            let mut ledger = LEDGER.lock().unwrap();
            ledger.reserved += 123;
            ledger.active.insert(dir.clone());
        }
        let budget = Budget {
            name: "cortexverify0x0.slice".into(),
            dir: dir.clone(),
            limit: 123,
            procs: None,
            created: false,
        };
        drop(budget);
        assert_eq!(LEDGER.lock().unwrap().reserved, before);
        assert!(!LEDGER.lock().unwrap().active.contains(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Needs the user manager of a desktop session; skipped where there is none (the
    /// no-paid runner points XDG at a scratch directory).
    fn budgeted(total: u64) -> Option<Budget> {
        let own = crate::native_command_scope::own_cgroup()?;
        let manager = Path::new(CGROUP_ROOT).join(manager_cgroup(&own)?.trim_start_matches('/'));
        let budget = acquire_in(total, &manager, None);
        if budget.is_none() {
            eprintln!("skipped: no usable user manager or delegated cgroup");
        }
        budget
    }

    #[tokio::test]
    async fn a_command_in_a_budget_runs_in_its_slice_and_an_oom_is_settled_alone() {
        let _serial = LEDGER_TESTS.lock().await;
        // 70% of a 320 MB "machine", or its 32 MB floor when other tests hold the budget.
        let Some(budget) = budgeted(320_000_000) else {
            return;
        };
        assert!((32_000_000..=224_000_000).contains(&budget.limit()));
        let mut command = tokio::process::Command::new("/bin/sh");
        command.args(["-c", "cat /proc/self/cgroup"]);
        budget.join_on_exec(&mut command);
        let output = command.output().await.unwrap();
        let cgroup = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(
            cgroup.contains(&budget.name),
            "the child ran in the slice: {cgroup}"
        );
        assert!(!budget.outcome().oom_killed);

        // Test the hard limit in this disposable slice. MemoryHigh throttling
        // can take minutes to reach MemoryMax, even with one large allocation.
        std::fs::write(budget.dir.join("memory.high"), b"max")
            .expect("disable throttling in the OOM fixture's slice");
        let mut hog = tokio::process::Command::new("dd");
        hog.kill_on_drop(true);
        hog.args([
            "if=/dev/zero",
            "of=/dev/null",
            "bs=500000000",
            "count=1",
            "status=none",
        ]);
        budget.join_on_exec(&mut hog);
        let output = tokio::time::timeout(Duration::from_secs(20), hog.output())
            .await
            .expect("the memory-pressure fixture did not exit within 20 seconds")
            .unwrap();
        let outcome = budget.finish();
        assert!(
            !output.status.success() && outcome.oom_killed,
            "expected a failed child and a kernel OOM kill in the slice: status={}, outcome={outcome:?}, stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr),
        );
    }

    #[tokio::test]
    async fn stopping_a_budget_kills_what_is_left_and_removes_the_slice() {
        let _serial = LEDGER_TESTS.lock().await;
        let Some(budget) = budgeted(64_000_000_000) else {
            return;
        };
        let mut command = tokio::process::Command::new("/bin/sleep");
        command.arg("60");
        budget.join_on_exec(&mut command);
        let mut child = command.spawn().unwrap();
        let dir = budget.dir.clone();
        drop(budget);
        let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await
            .expect("the slice kill reached the child")
            .unwrap();
        assert!(!status.success());
        let started = Instant::now();
        while dir.exists() && started.elapsed() < Duration::from_secs(10) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!dir.exists(), "the slice was removed");
    }
}
