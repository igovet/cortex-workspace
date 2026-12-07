//! Admission for runtime-owned launches. A permit is not an OS memory limit.
use cortex_core::{
    channels, lifecycle, ownership, store::executor::StoreExecutor, CoreError, CoreResult,
};
use serde_json::json;
use std::{
    fs,
    future::Future,
    io,
    os::linux::net::SocketAddrExt,
    os::unix::net::{SocketAddr, UnixDatagram},
    path::{Component, Path},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const CGROUP_ROOT: &str = "/sys/fs/cgroup";
const MAX_SLOTS: u8 = 8;
const DEFAULT_AUTO_MAX: u8 = 4;

fn pressure_avg10(sample: &str, kind: &str) -> Option<f64> {
    let mut fields = sample
        .lines()
        .map(str::split_whitespace)
        .find_map(|mut fields| (fields.next()? == kind).then_some(fields))?;
    fields
        .find_map(|field| field.strip_prefix("avg10="))?
        .parse::<f64>()
        .ok()
        .filter(|value| (0.0..=100.0).contains(value))
}

// Combine each level independently: an unlimited service may be throttled by
// its own memory.high or by a parent shared with other active projects.
fn cgroup_memory(stat: &str, root: &Path) -> Option<Memory> {
    let relative = stat.lines().find_map(|line| line.strip_prefix("0::/"))?;
    let relative = Path::new(relative);
    if relative
        .components()
        .any(|part| !matches!(part, Component::Normal(_)))
    {
        return None;
    }
    let mut group = root.join(relative);
    if !group.is_dir() {
        return None;
    }
    let mut memory = Memory::default();
    loop {
        if let Ok(pressure) = fs::read_to_string(group.join("memory.pressure")) {
            memory.merge_pressure(&pressure);
        }
        let mut cap = None;
        for name in ["memory.max", "memory.high"] {
            let maximum = fs::read_to_string(group.join(name));
            match maximum {
                Ok(maximum) if maximum.trim() == "max" => {}
                Ok(maximum) => {
                    if let Ok(maximum) = maximum.trim().parse::<u64>() {
                        cap = Some(cap.map_or(maximum, |earlier: u64| earlier.min(maximum)));
                    } else {
                        memory.limit_unreadable = true;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) => memory.limit_unreadable = true,
            }
        }
        if let Some(maximum) = cap {
            let current = fs::read_to_string(group.join("memory.current"))
                .ok()
                .and_then(|raw| raw.trim().parse::<u64>().ok());
            let inactive_file = fs::read_to_string(group.join("memory.stat"))
                .ok()
                .and_then(|stats| {
                    stats
                        .lines()
                        .find_map(|line| line.strip_prefix("inactive_file "))
                        .and_then(|bytes| bytes.trim().parse::<u64>().ok())
                })
                .unwrap_or(0);
            if let Some(current) = current {
                let kib = maximum.saturating_sub(current.saturating_sub(inactive_file)) / 1024;
                memory.available_kib =
                    Some(memory.available_kib.map_or(kib, |earlier| earlier.min(kib)));
            } else {
                memory.limit_unreadable = true;
            }
        }
        if group == root {
            break;
        }
        group.pop();
    }
    Some(memory)
}

#[derive(Clone, Copy, Default)]
struct Memory {
    limit_unreadable: bool,
    pressure_hold: bool,
    some_avg10: Option<f64>,
    available_kib: Option<u64>,
    full_avg10: Option<f64>,
}

impl Memory {
    fn merge_pressure(&mut self, text: &str) {
        for (field, kind) in [
            (&mut self.some_avg10, "some"),
            (&mut self.full_avg10, "full"),
        ] {
            if let Some(value) = pressure_avg10(text, kind) {
                *field = Some(field.map_or(value, |prior| value.max(prior)));
            }
        }
    }

    fn parse(meminfo: &str, pressure: &str) -> Self {
        let kib = |key| {
            let mut fields = meminfo
                .lines()
                .find_map(|line| line.strip_prefix(key))?
                .split_whitespace();
            let value = fields.next()?.parse().ok()?;
            (fields.next()? == "kB").then_some(value)
        };
        Self {
            available_kib: kib("MemAvailable:"),
            full_avg10: pressure_avg10(pressure, "full"),
            some_avg10: pressure_avg10(pressure, "some"),
            ..Self::default()
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Host {
    memory: Memory,
    cpus: usize,
    cpu_pressure: Option<f64>,
}

impl Host {
    fn read() -> Self {
        let mut memory = Memory::parse(
            &fs::read_to_string("/proc/meminfo").unwrap_or_default(),
            &fs::read_to_string("/proc/pressure/memory").unwrap_or_default(),
        );
        let cgroup = fs::read_to_string("/proc/self/cgroup")
            .ok()
            .and_then(|stat| cgroup_memory(&stat, Path::new(CGROUP_ROOT)));
        if let Some(group) = cgroup {
            memory.full_avg10 = memory
                .full_avg10
                .into_iter()
                .chain(group.full_avg10)
                .reduce(f64::max);
            memory.some_avg10 = memory
                .some_avg10
                .into_iter()
                .chain(group.some_avg10)
                .reduce(f64::max);
        }
        if let Some(remaining) = cgroup.and_then(|m| m.available_kib) {
            memory.available_kib = Some(
                memory
                    .available_kib
                    .map_or(remaining, |host| host.min(remaining)),
            );
        }
        let mut host = Self {
            memory,
            ..Self::default()
        };
        if cgroup.is_some_and(|group| !group.limit_unreadable) {
            // Linux available_parallelism considers CPU affinity and cgroup quotas.
            host.cpus = std::thread::available_parallelism().map_or(1, usize::from);
            host.cpu_pressure = fs::read_to_string("/proc/pressure/cpu")
                .ok()
                .and_then(|sample| pressure_avg10(&sample, "some"));
        }
        host
    }

    fn sample() -> Self {
        static ADMISSION: Mutex<PressureAdmission> = Mutex::new(PressureAdmission::new());
        ADMISSION.lock().unwrap_or_else(|e| e.into_inner()).sample(
            Instant::now(),
            Limits::host(),
            Self::read,
        )
    }

    fn parallel_slots(
        self,
        reserve_kib: u64,
        per_slot_kib: u64,
        cpus_per_slot: usize,
        ceiling: u8,
    ) -> usize {
        if self.cpu_pressure.is_none_or(|value| value >= 25.0)
            || self.memory.full_avg10.is_none_or(|value| value >= 1.0)
        {
            return 1;
        }
        let Some(available) = self.memory.available_kib else {
            return 1;
        };
        let by_memory = (available.saturating_sub(reserve_kib) / per_slot_kib)
            .clamp(1, ceiling.into()) as usize;
        by_memory.min((self.cpus / cpus_per_slot).clamp(1, ceiling.into()))
    }
}

/// Shared by all launch paths and project stores in this service. PSI's avg10
/// already reports sustained stalls; latch on entry, require a quiet window
/// before reopening. Concurrent waiters reuse the same sample.
struct PressureAdmission {
    cached: Option<(Instant, Host)>,
    held: bool,
    quiet_since: Option<Instant>,
}

impl PressureAdmission {
    const fn new() -> Self {
        Self {
            cached: None,
            held: false,
            quiet_since: None,
        }
    }

    fn sample(&mut self, now: Instant, limits: Limits, read: impl FnOnce() -> Host) -> Host {
        if let Some((at, host)) = self.cached {
            if now.duration_since(at) < Duration::from_secs(1) {
                return host;
            }
        }
        let mut host = read();
        let m = host.memory;
        if m.full_avg10.is_some_and(|p| p >= 5.0)
            || m.some_avg10.is_some_and(|p| p >= 20.0)
            || m.available_kib.is_some_and(|kib| kib < limits.heavy_kib)
        {
            self.held = true;
            self.quiet_since = None;
        } else if self.held {
            let quiet = m.full_avg10.is_none_or(|p| p < 1.0)
                && m.some_avg10.is_none_or(|p| p < 5.0)
                && m.available_kib.is_none_or(|kib| kib >= limits.heavy_kib);
            if quiet {
                self.held = now.duration_since(*self.quiet_since.get_or_insert(now))
                    < Duration::from_secs(10);
            } else {
                self.quiet_since = None;
            }
        }
        host.memory.pressure_hold = self.held;
        self.cached = Some((now, host));
        host
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Work {
    Engine,
    Light,
    Heavy,
}

impl Work {
    /// Recognize tool names even inside common wrappers, shell strings or absolute paths.
    /// This is a conservative scheduling heuristic, not a shell parser or a security control.
    pub(super) fn command(argv: &[String]) -> Self {
        if argv
            .iter()
            .flat_map(|arg| {
                arg.split(|c: char| {
                    !c.is_ascii_alphanumeric() && !matches!(c, '/' | '_' | '-' | '.' | '+')
                })
            })
            .any(|word| {
                let base = Path::new(word)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default();
                matches!(
                    base,
                    "cargo"
                        | "rustc"
                        | "npm"
                        | "npx"
                        | "pnpm"
                        | "yarn"
                        | "bun"
                        | "make"
                        | "gmake"
                        | "cmake"
                        | "ninja"
                        | "meson"
                        | "bazel"
                        | "gradle"
                        | "gradlew"
                        | "mvn"
                        | "go"
                        | "gcc"
                        | "g++"
                        | "clang"
                        | "node"
                        | "tsc"
                        | "vite"
                        | "webpack"
                        | "vitest"
                        | "docker"
                        | "podman"
                        | "dpkg-deb"
                        | "debuild"
                        | "rpmbuild"
                        | "cortex-xtask"
                        | "cortex-xtask.sh"
                        | "web-dev.sh"
                ) || base.starts_with("build-")
                    || base.ends_with(".sh")
            })
        {
            Self::Heavy
        } else {
            Self::Light
        }
    }
}

#[derive(Clone, Copy)]
struct Limits {
    critical_kib: u64,
    heavy_kib: u64,
    slots: Option<u8>,
    auto_max: u8,
}

impl Limits {
    fn host() -> Self {
        fn number(name: &str, min: u64, max: u64) -> Option<u64> {
            std::env::var(name)
                .ok()
                .and_then(|v| v.parse().ok())
                .filter(|n| (min..=max).contains(n))
        }
        let critical = number("CORTEX_MEMORY_CRITICAL_MIB", 64, 1_048_576).unwrap_or(512);
        let heavy = number("CORTEX_MEMORY_HEAVY_MIB", 64, 1_048_576).unwrap_or(1536);
        Self {
            critical_kib: critical * 1024,
            heavy_kib: heavy.max(critical) * 1024,
            slots: number("CORTEX_HEAVY_COMMAND_LIMIT", 1, MAX_SLOTS.into()).map(|n| n as u8),
            auto_max: number("CORTEX_HEAVY_COMMAND_AUTO_MAX", 1, MAX_SLOTS.into())
                .map_or(DEFAULT_AUTO_MAX, |n| n as u8),
        }
    }

    fn pressure(self, sample: Memory, work: Work) -> Option<&'static str> {
        if sample.full_avg10.is_some_and(|avg| avg >= 10.0)
            || sample
                .available_kib
                .is_some_and(|available| available < self.critical_kib)
        {
            return Some("memory_critical");
        }
        if work != Work::Light && sample.pressure_hold {
            return Some("memory_headroom");
        }
        let floor = match work {
            Work::Engine | Work::Heavy => self.heavy_kib,
            _ => self.critical_kib,
        };
        sample
            .available_kib
            .filter(|&available| available < floor)
            .map(|_| "memory_headroom")
    }

    fn heavy_slots(self, host: Host) -> u8 {
        const PER_COMMAND_KIB: u64 = 4 * 1024 * 1024;
        self.slots.unwrap_or_else(|| {
            host.parallel_slots(self.heavy_kib, PER_COMMAND_KIB, 4, self.auto_max) as u8
        })
    }
}

/// Budget for independently checked out members of one Automatic sprint.
/// A missing pressure signal leaves a single admission slot. Active members
/// keep running when the budget contracts.
pub(super) fn sprint_task_limit() -> usize {
    sprint_limit(Limits::host(), Host::sample())
}

fn sprint_limit(limits: Limits, host: Host) -> usize {
    if limits.pressure(host.memory, Work::Engine).is_some() {
        return 0;
    }
    const PER_TASK_KIB: u64 = 2 * 1024 * 1024;
    host.parallel_slots(limits.heavy_kib, PER_TASK_KIB, 2, 4)
}

/// A Linux abstract socket is a kernel-owned lock, shared by Cortex processes
/// for this UID without touching a project, channel, HOME, or lock file.
/// The kernel releases it when the last descriptor closes.
pub(super) struct Permit {
    _slot: Option<UnixDatagram>,
}

fn bind_slot(namespace: &str, name: &str) -> CoreResult<Option<UnixDatagram>> {
    let address = SocketAddr::from_abstract_name(format!("{namespace}.{name}"))?;
    match UnixDatagram::bind_addr(&address) {
        Ok(socket) => Ok(Some(socket)),
        Err(error) if error.kind() == io::ErrorKind::AddrInUse => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn try_admit(
    source: impl FnOnce() -> Host,
    limits: Limits,
    work: Work,
    namespace: &str,
) -> CoreResult<Result<Permit, &'static str>> {
    let sample = source();
    if let Some(reason) = limits.pressure(sample.memory, work) {
        return Ok(Err(reason));
    }
    if work == Work::Heavy {
        let Some(_decision) = bind_slot(namespace, "command.admission")? else {
            return Ok(Err("heavy_command_slot"));
        };
        // Count occupied slots across the entire range. A running command in
        // a higher slot still counts after the dynamic budget contracts.
        let mut active = 0;
        let mut slot = None;
        for index in 0..MAX_SLOTS {
            match bind_slot(namespace, &format!("command.{index}"))? {
                Some(candidate) if slot.is_none() => slot = Some(candidate),
                Some(_) => {}
                None => active += 1,
            }
        }
        if active >= limits.heavy_slots(sample) {
            return Ok(Err("heavy_command_slot"));
        }
        return Ok(Ok(Permit { _slot: slot }));
    }
    let slot = if work == Work::Engine {
        bind_slot(namespace, "engine.0")?
    } else {
        None
    };
    if work == Work::Engine && slot.is_none() {
        return Ok(Err("engine_start_slot"));
    }
    Ok(Ok(Permit { _slot: slot }))
}

struct Notice {
    executor: Arc<StoreExecutor>,
    task: String,
    id: String,
    ended: bool,
}

impl Notice {
    fn end(&self) -> CoreResult<tokio::sync::oneshot::Receiver<CoreResult<()>>> {
        let (task, id) = (self.task.clone(), self.id.clone());
        self.executor.write(move |db| {
            lifecycle::event_tx(
                db,
                &task,
                "NATIVE_RESOURCE_WAIT_ENDED",
                json!({"wait_id":id}),
            )?;
            Ok(())
        })
    }

    async fn finish(mut self) -> CoreResult<()> {
        receive(self.end()?).await?;
        self.ended = true;
        Ok(())
    }
}

impl Drop for Notice {
    fn drop(&mut self) {
        if !self.ended {
            // Cancellation can drop the awaiting tool or turn. The update is
            // queued on the owned writer; its receiver need not remain live.
            let _ = self.end();
        }
    }
}

async fn receive<T>(receiver: tokio::sync::oneshot::Receiver<CoreResult<T>>) -> CoreResult<T> {
    receiver
        .await
        .map_err(|_| CoreError::Refused("native_host_closed"))?
}

/// Environment variable that gives one process its own admission namespace. The slots are
/// otherwise shared by every Cortex process of this user, which is the point for the
/// service; a test process or an isolated service sets it so that its heavy commands never
/// queue behind unrelated work on the host (host memory and pressure gates still apply).
pub const NAMESPACE_ENV: &str = "CORTEX_RESOURCE_NAMESPACE";

fn namespace_for(euid: u32, private: Option<&str>) -> String {
    let namespace = format!("cortex.resource.v1.{euid}");
    match private {
        // Only plain name characters reach the abstract socket address.
        Some(suffix)
            if !suffix.is_empty()
                && suffix.len() <= 64
                && suffix
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_')) =>
        {
            format!("{namespace}.{suffix}")
        }
        _ => namespace,
    }
}

fn admission_namespace() -> String {
    let namespace = namespace_for(
        unsafe { libc::geteuid() },
        std::env::var(NAMESPACE_ENV).ok().as_deref(),
    );
    // Unit tests still contend within the process, but not with other test
    // binaries or the running service for this user.
    #[cfg(test)]
    let namespace = format!("{namespace}.test.{}", std::process::id());
    namespace
}

/// One physical shared verifier consumes one heavy slot, regardless of how many
/// independently authorized tasks are attached to it. Its last consumer owns
/// cancellation; no single task can stop another consumer's check.
pub(super) async fn shared_command(
    mut cancel: tokio::sync::watch::Receiver<bool>,
) -> CoreResult<Permit> {
    let namespace = admission_namespace();
    let limits = Limits::host();
    loop {
        if *cancel.borrow() {
            return Err(CoreError::Refused("owner_stopped"));
        }
        let retry = match try_admit(Host::sample, limits, Work::Heavy, &namespace)? {
            Ok(permit) => {
                if *cancel.borrow() {
                    return Err(CoreError::Refused("owner_stopped"));
                }
                return Ok(permit);
            }
            Err("heavy_command_slot") => Duration::from_millis(250),
            Err(_) => Duration::from_secs(1),
        };
        tokio::select! {
            _ = tokio::time::sleep(retry) => {},
            changed = cancel.changed() => { if changed.is_err() { return Err(CoreError::Refused("owner_stopped")); } }
        }
    }
}

/// How long starting a new budgeted verification slice waits for memory headroom
/// before it starts anyway (`native_command_budget`). The wait uses the same host
/// observations as launch admission (`Limits::pressure` for heavy work: PSI stalls, the
/// quiet window after a stall and the available-memory floors), so a build is never
/// piled onto a host that is already stalling. It is bounded so verification can never
/// wait forever on a host that stays busy: the slice's own memory limit and the
/// aggregate budget still protect the service after the bound.
pub(crate) const SLICE_HEADROOM_WAIT: Duration = Duration::from_secs(30);

/// Wait, bounded by [`SLICE_HEADROOM_WAIT`], while the host reports memory pressure for
/// heavy work. `None` when no wait was needed; otherwise how long it waited and the last
/// pressure reason seen (the wait also ends when the caller cancels).
pub(crate) async fn slice_headroom(
    cancel: &tokio::sync::watch::Receiver<bool>,
) -> Option<(Duration, &'static str)> {
    headroom_wait(
        Limits::host(),
        Host::sample,
        SLICE_HEADROOM_WAIT,
        Duration::from_millis(500),
        cancel,
    )
    .await
}

async fn headroom_wait(
    limits: Limits,
    source: impl Fn() -> Host,
    bound: Duration,
    poll: Duration,
    cancel: &tokio::sync::watch::Receiver<bool>,
) -> Option<(Duration, &'static str)> {
    let started = Instant::now();
    let mut reason = None;
    loop {
        match limits.pressure(source().memory, Work::Heavy) {
            None => break,
            Some(seen) => reason = Some(seen),
        }
        if *cancel.borrow() || started.elapsed() >= bound {
            break;
        }
        tokio::time::sleep(poll).await;
    }
    reason.map(|reason| (started.elapsed(), reason))
}

/// Existing authority is rechecked while queued and immediately after admission.
/// No receipt claims a payload started while it was waiting.
pub(super) async fn admit<F>(
    executor: &Arc<StoreExecutor>,
    task: &str,
    assignment: Option<&str>,
    epoch: i64,
    work: Work,
    authorize: impl Fn() -> F,
) -> CoreResult<Permit>
where
    F: Future<Output = CoreResult<()>> + Send,
{
    let namespace = admission_namespace();
    let limits = Limits::host();
    wait_for_admission(executor, task, assignment, epoch, authorize, || {
        try_admit(Host::sample, limits, work, &namespace)
    })
    .await
}

async fn wait_for_admission<F>(
    executor: &Arc<StoreExecutor>,
    task: &str,
    assignment: Option<&str>,
    epoch: i64,
    authorize: impl Fn() -> F,
    try_launch: impl Fn() -> CoreResult<Result<Permit, &'static str>>,
) -> CoreResult<Permit>
where
    F: Future<Output = CoreResult<()>> + Send,
{
    let mut notice: Option<(Notice, &str)> = None;
    loop {
        authorize().await?;
        match try_launch()? {
            Ok(permit) => {
                if let Some((notice, _)) = notice.take() {
                    notice.finish().await?;
                }
                authorize().await?;
                return Ok(permit);
            }
            Err(reason) => {
                if notice.as_ref().is_none_or(|(_, last)| *last != reason) {
                    if let Some((notice, _)) = notice.take() {
                        notice.finish().await?;
                    }
                    let id = crate::native_effects::identity()?;
                    let wait = Notice {
                        executor: executor.clone(),
                        task: task.into(),
                        id: id.clone(),
                        ended: false,
                    };
                    let (task, assignment) = (task.to_owned(), assignment.map(str::to_owned));
                    receive(executor.write(move |db| {
                        let (_, revision) = lifecycle::domain::task_tx(db, &task)?;
                        lifecycle::event_tx(
                            db,
                            &task,
                            "NATIVE_RESOURCE_WAITING",
                            json!({
                                "wait_id":id, "assignment_ref":assignment, "owner_epoch":epoch,
                                "revision":revision, "reason":reason
                            }),
                        )?;
                        Ok(())
                    })?)
                    .await?;
                    notice = Some((wait, reason));
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

pub(super) async fn channel(
    executor: &Arc<StoreExecutor>,
    credential: &channels::Credential,
    identity: &channels::Identity,
    mode: &str,
    work: Work,
) -> CoreResult<Permit> {
    admit(
        executor,
        &identity.task,
        identity.assignment.as_deref(),
        identity.epoch,
        work,
        || async {
            let (c, mode) = (credential.clone(), mode.to_owned());
            receive(executor.read(move |db| {
                let active = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
                if cortex_core::access::current(db, &active.task)? != mode {
                    return Err(CoreError::Refused("channel_or_access_changed"));
                }
                Ok(())
            })?)
            .await
        },
    )
    .await
}

pub(super) async fn launch_authority(
    executor: &Arc<StoreExecutor>,
    task: &str,
    owner: &ownership::OwnerEpoch,
    credential: &channels::Credential,
) -> CoreResult<()> {
    let (task, owner, c) = (task.to_owned(), owner.clone(), credential.clone());
    receive(executor.write(move |db| {
        ownership::check_tx(db, &task, &owner)?;
        channels::authenticate(db, &c.channel_id, c.secret(), false)?;
        Ok(())
    })?)
    .await
}

/// A short background fetch shares one permit across projects and never queues.
/// Keep enough headroom to unpack incoming objects even when a build is active.
fn try_background_fetch(host: Host, limits: Limits, namespace: &str) -> CoreResult<Option<Permit>> {
    if limits.pressure(host.memory, Work::Heavy).is_some()
        || host.memory.full_avg10.is_some_and(|avg| avg >= 1.0)
        || host.cpu_pressure.is_some_and(|avg| avg >= 25.0)
    {
        return Ok(None);
    }
    Ok(bind_slot(namespace, "git.fetch")?.map(|slot| Permit { _slot: Some(slot) }))
}

pub(super) fn background_fetch() -> Option<Permit> {
    try_background_fetch(Host::sample(), Limits::host(), &admission_namespace())
        .ok()
        .flatten()
}

#[cfg(test)]
pub(super) fn background_fetch_for_test() -> Permit {
    let namespace = format!(
        "cortex.test.{}.{}",
        std::process::id(),
        crate::native_effects::identity().unwrap()
    );
    try_background_fetch(
        Host {
            memory: Memory {
                available_kib: Some(12 * 1024 * 1024),
                full_avg10: Some(0.0),
                ..Memory::default()
            },
            cpus: 8,
            cpu_pressure: Some(0.0),
        },
        Limits {
            critical_kib: 512 * 1024,
            heavy_kib: 1536 * 1024,
            slots: Some(1),
            auto_max: DEFAULT_AUTO_MAX,
        },
        &namespace,
    )
    .expect("test background-fetch admission must be available")
    .expect("test background-fetch slot must be available")
}

pub(super) fn auxiliary_engine() -> Result<Permit, &'static str> {
    let namespace = admission_namespace();
    try_admit(Host::sample, Limits::host(), Work::Engine, &namespace)
        .map_err(|_| "resource_admission_unavailable")?
        .map_err(|reason| {
            if reason == "engine_start_slot" {
                "engine_start_busy"
            } else {
                "waiting_for_memory"
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn host_memory_admission_queues_and_resumes_without_a_start_event() {
        let identity = crate::native_effects::identity().unwrap();
        let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
        assert!(crate::hermetic::is_private_home(&home));
        let limits = Limits {
            critical_kib: 512,
            heavy_kib: 1024,
            slots: Some(1),
            auto_max: 4,
        };
        let namespace = format!("cortex.test.{identity}");
        let start = Instant::now();
        let mut gate = PressureAdmission::new();
        // Virtual timestamps advance only at explicit observations. Both
        // real store queues consult this service-wide capacity sample.
        let host = Arc::new(Mutex::new(
            gate.sample(start, limits, || sample(16, 7.0, 16, Some(0.0))),
        ));
        let mut queued = Vec::new();
        for (project, work) in [("alpha", Work::Engine), ("beta", Work::Heavy)] {
            let root = home.join(format!("resource-{identity}-{project}"));
            std::fs::create_dir(&root).unwrap();
            let executor = tokio::task::spawn_blocking(move || {
                Arc::new(StoreExecutor::open(crate::native_runtime::key(&root).unwrap()).unwrap())
            })
            .await
            .unwrap();
            let owner = receive(
                executor
                    .publication(|store| {
                        lifecycle::TaskMachine::new(store).create("t", "Capacity", "owner")
                    })
                    .unwrap(),
            )
            .await
            .unwrap();
            let (store, host, namespace) = (executor.clone(), host.clone(), namespace.clone());
            let launch = tokio::spawn(async move {
                wait_for_admission(
                    &store,
                    "t",
                    None,
                    owner.epoch,
                    || async { Ok(()) },
                    || try_admit(|| *host.lock().unwrap(), limits, work, &namespace),
                )
                .await
            });
            queued.push((executor, launch));
        }
        for (store, launch) in &queued {
            tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    let waiting = receive(store.read(|db| Ok(db.query_row(
                        "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='NATIVE_RESOURCE_WAITING'",
                        [],|row| row.get::<_,i64>(0))?)).unwrap()).await.unwrap();
                    if waiting == 1 {break;}
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }).await.unwrap();
            assert!(!launch.is_finished());
        }
        let quiet = || sample(16, 0.0, 16, Some(0.0));
        *host.lock().unwrap() = gate.sample(start + Duration::from_secs(1), limits, quiet);
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert!(queued.iter().all(|(_, launch)| !launch.is_finished()));
        *host.lock().unwrap() = gate.sample(start + Duration::from_secs(11), limits, quiet);
        for (store, launch) in queued {
            let _permit = tokio::time::timeout(Duration::from_secs(8), launch)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let counts = receive(store.read(|db| Ok(db.query_row(
                "SELECT count(*) FILTER (WHERE type='NATIVE_RESOURCE_WAITING'),
                 count(*) FILTER (WHERE type='NATIVE_RESOURCE_WAIT_ENDED'),count(*) FILTER (WHERE type='NATIVE_COMMAND_STARTED')
                 FROM runtime_events WHERE task_id='t'", [],|row| Ok((row.get::<_,i64>(0)?,row.get::<_,i64>(1)?,row.get::<_,i64>(2)?)))?)).unwrap()).await.unwrap();
            assert_eq!(counts, (1, 1, 0));
        }
    }

    #[test]
    fn isolated_sprint_budget_counts_cpu_memory_and_pressure() {
        let limits = Limits {
            critical_kib: 512 * 1024,
            heavy_kib: 1536 * 1024,
            slots: None,
            auto_max: DEFAULT_AUTO_MAX,
        };
        assert_eq!(sprint_limit(limits, sample(16, 0.0, 16, Some(0.0))), 4);
        assert_eq!(sprint_limit(limits, sample(16, 0.0, 4, Some(0.0))), 2);
        assert_eq!(sprint_limit(limits, sample(5, 0.0, 16, Some(0.0))), 1);
        assert_eq!(sprint_limit(limits, sample(16, 1.0, 16, Some(0.0))), 1);
        assert_eq!(sprint_limit(limits, sample(16, 0.0, 16, Some(30.0))), 1);
        assert_eq!(sprint_limit(limits, sample(16, 0.0, 16, None)), 1);
        assert_eq!(sprint_limit(limits, sample(1, 0.0, 16, Some(0.0))), 0);
    }

    fn sample(gib: u64, full_avg10: f64, cpus: usize, cpu_pressure: Option<f64>) -> Host {
        Host {
            memory: Memory {
                available_kib: Some(gib * 1024 * 1024),
                full_avg10: Some(full_avg10),
                ..Memory::default()
            },
            cpus,
            cpu_pressure,
        }
    }

    #[test]
    fn heavy_slot_budget_follows_headroom_pressure_and_explicit_limit() {
        let limits = Limits {
            critical_kib: 512 * 1024,
            heavy_kib: 1536 * 1024,
            slots: None,
            auto_max: DEFAULT_AUTO_MAX,
        };
        assert_eq!(limits.heavy_slots(sample(64, 0.0, 32, Some(0.0))), 4);
        assert_eq!(limits.heavy_slots(sample(16, 0.0, 8, Some(0.0))), 2);
        assert_eq!(limits.heavy_slots(sample(9, 0.0, 32, Some(0.0))), 1);
        assert_eq!(limits.heavy_slots(sample(64, 1.0, 32, Some(0.0))), 1);
        assert_eq!(limits.heavy_slots(sample(64, 0.0, 32, Some(25.0))), 1);
        assert_eq!(limits.heavy_slots(sample(64, 0.0, 32, None)), 1);
        assert_eq!(limits.heavy_slots(Host::default()), 1);
        assert_eq!(
            Limits {
                slots: Some(7),
                ..limits
            }
            .heavy_slots(Host::default()),
            7
        );
    }

    #[test]
    fn raised_auto_ceiling_still_tracks_resources_and_leaves_sprint_limit_unchanged() {
        let limits = Limits {
            critical_kib: 512 * 1024,
            heavy_kib: 1536 * 1024,
            slots: None,
            auto_max: 8,
        };
        assert_eq!(limits.heavy_slots(sample(64, 0.0, 32, Some(0.0))), 8);
        assert_eq!(limits.heavy_slots(sample(64, 0.0, 20, Some(0.0))), 5);
        assert_eq!(limits.heavy_slots(sample(12, 0.0, 32, Some(0.0))), 2);
        assert_eq!(limits.heavy_slots(sample(64, 1.0, 32, Some(0.0))), 1);
        assert_eq!(sprint_limit(limits, sample(64, 0.0, 32, Some(0.0))), 4);
    }

    #[test]
    fn background_fetch_can_overlap_a_build_but_yields_to_another_fetch_or_host_pressure() {
        let limits = Limits {
            critical_kib: 512 * 1024,
            heavy_kib: 1536 * 1024,
            slots: Some(1),
            auto_max: DEFAULT_AUTO_MAX,
        };
        let namespace = format!(
            "cortex.test.{}.{}",
            std::process::id(),
            crate::native_effects::identity().unwrap()
        );
        let quiet = || sample(12, 0.0, 8, Some(0.0));
        let build = try_admit(quiet, limits, Work::Heavy, &namespace)
            .unwrap()
            .ok()
            .unwrap();
        let fetch = try_background_fetch(quiet(), limits, &namespace)
            .unwrap()
            .unwrap();
        assert!(try_background_fetch(quiet(), limits, &namespace)
            .unwrap()
            .is_none());
        assert_eq!(
            try_admit(quiet, limits, Work::Heavy, &namespace)
                .unwrap()
                .err(),
            Some("heavy_command_slot")
        );
        drop(fetch);
        assert!(
            eventually(|| try_background_fetch(quiet(), limits, &namespace).unwrap()).is_some()
        );
        drop(build);
        for host in [
            sample(1, 0.0, 8, Some(0.0)),
            sample(12, 1.0, 8, Some(0.0)),
            sample(12, 0.0, 8, Some(25.0)),
        ] {
            assert!(try_background_fetch(host, limits, &namespace)
                .unwrap()
                .is_none());
        }
    }

    #[test]
    fn heavy_commands_share_capacity_across_budget_contraction() {
        let limits = Limits {
            critical_kib: 512 * 1024,
            heavy_kib: 1536 * 1024,
            slots: None,
            auto_max: DEFAULT_AUTO_MAX,
        };
        let namespace = format!(
            "cortex.test.{}.{}",
            std::process::id(),
            crate::native_effects::identity().unwrap()
        );
        let ample = || sample(16, 0.0, 8, Some(0.0));
        let constrained = || sample(3, 0.0, 8, Some(0.0));
        let acquire =
            |sample: fn() -> Host| try_admit(sample, limits, Work::Heavy, &namespace).unwrap();
        let first = acquire(ample).ok().unwrap();
        let second = acquire(ample).ok().unwrap();
        assert_eq!(acquire(ample).err(), Some("heavy_command_slot"));
        drop(first);
        assert_eq!(acquire(constrained).err(), Some("heavy_command_slot"));
        drop(second);
        assert!(eventually(|| acquire(constrained).ok()).is_some());
    }

    #[test]
    fn mixed_project_launches_wait_through_pressure_and_share_recovery() {
        let limits = Limits {
            critical_kib: 512 * 1024,
            heavy_kib: 1536 * 1024,
            slots: Some(1),
            auto_max: 4,
        };
        let namespace = format!("cortex.test.{}", crate::native_effects::identity().unwrap());
        let start = Instant::now();
        let mut admission = PressureAdmission::new();
        let mut observe = |second: u64, full, some| {
            admission.sample(start + Duration::from_secs(second), limits, || {
                let mut h = sample(16, full, 16, Some(0.0));
                h.memory.some_avg10 = Some(some);
                h
            })
        };
        let admit = |host, work| try_admit(|| host, limits, work, &namespace).unwrap();
        let running = admit(observe(0, 0.0, 0.0), Work::Heavy).unwrap();
        let pressured = observe(1, 0.5, 23.0);
        assert!(admit(pressured, Work::Light).is_ok());
        for (second, full, some) in [
            (1, 0.0, 0.0),
            (2, 0.0, 0.0),
            (8, 1.1, 0.0),
            (9, 0.0, 0.0),
            (18, 0.0, 0.0),
        ] {
            let host = observe(second, full, some);
            for work in [Work::Heavy, Work::Engine] {
                assert!(matches!(admit(host, work), Err("memory_headroom")));
            }
            assert_eq!(sprint_limit(limits, host), 0);
        }
        let healthy = observe(19, 0.0, 0.0);
        assert!(admit(healthy, Work::Engine).is_ok());
        assert!(matches!(
            admit(healthy, Work::Heavy),
            Err("heavy_command_slot")
        ));
        assert!(sprint_limit(limits, healthy) > 0);
        drop(running);
        assert!(eventually(|| admit(healthy, Work::Heavy).ok()).is_some());
        assert!(matches!(
            admit(observe(20, 11.0, 12.0), Work::Light),
            Err("memory_critical")
        ));
    }

    #[test]
    fn cgroup_memory_uses_the_tightest_ancestor_and_reclaimable_cache() {
        struct Fixture(std::path::PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let identity = crate::native_effects::identity().unwrap();
        let fixture = Fixture(std::env::temp_dir().join(format!("cortex-cgroup-{identity}")));
        let root = &fixture.0;
        fs::create_dir_all(root.join("parent/child")).unwrap();
        fs::write(root.join("memory.max"), 8192.to_string()).unwrap();
        fs::write(root.join("memory.current"), 4096.to_string()).unwrap();
        fs::write(root.join("parent/memory.max"), 8192.to_string()).unwrap();
        fs::write(root.join("parent/memory.current"), 7168.to_string()).unwrap();
        fs::write(root.join("parent/memory.stat"), "inactive_file 1024\n").unwrap();
        fs::write(root.join("parent/child/memory.max"), "max\n").unwrap();
        assert_eq!(
            cgroup_memory("0::/parent/child\n", root).map(|m| m.available_kib),
            Some(Some(2))
        );
        assert_eq!(
            cgroup_memory("0::/\n", root).map(|m| m.available_kib),
            Some(Some(4))
        );
        fs::write(root.join("parent/memory.high"), "7168").unwrap();
        fs::write(
            root.join("parent/memory.pressure"),
            "full avg10=6.25
some avg10=12.0
",
        )
        .unwrap();
        fs::write(
            root.join("parent/child/memory.pressure"),
            "full avg10=1.0
some avg10=24.0
",
        )
        .unwrap();
        let observed = cgroup_memory(
            "0::/parent/child
",
            root,
        )
        .unwrap();
        assert_eq!(observed.available_kib, Some(1));
        assert_eq!(observed.full_avg10, Some(6.25));
        assert_eq!(observed.some_avg10, Some(24.0));
        fs::write(root.join("parent/child/memory.max"), "unreadable").unwrap();
        let partial = cgroup_memory("0::/parent/child\n", root).unwrap();
        assert!(partial.limit_unreadable);
        assert_eq!(partial.full_avg10, Some(6.25));
        assert_eq!(partial.available_kib, Some(1));
        assert_eq!(
            cgroup_memory("0::/absent\n", root).map(|m| m.available_kib),
            None
        );
        assert_eq!(
            cgroup_memory("0::/parent/../child\n", root).map(|m| m.available_kib),
            None
        );
    }

    /// Run `attempt` until it yields `Some`, for at most five seconds. A released slot is a
    /// closed socket, but a process forked by a parallel test still holds a copy of it until
    /// it executes, so a bind right after a release can fail (a probe with other threads
    /// forking saw a rebind fail in about four of ten rounds). The service's own waiters retry
    /// every few hundred milliseconds for the same reason.
    fn eventually<T>(mut attempt: impl FnMut() -> Option<T>) -> Option<T> {
        let started = Instant::now();
        loop {
            if let Some(value) = attempt() {
                return Some(value);
            }
            if started.elapsed() > Duration::from_secs(5) {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_private_namespace_separates_slots_from_the_host_wide_ones() {
        let shared = namespace_for(1000, None);
        assert_eq!(shared, "cortex.resource.v1.1000");
        let private = namespace_for(1000, Some("test.4242"));
        assert_ne!(private, shared);
        // A heavy command of the private namespace is admitted while the shared slot is held.
        let held = bind_slot(&format!("{shared}.unit.{}", std::process::id()), "command.0")
            .unwrap()
            .unwrap();
        let name = format!("{private}.unit.{}", std::process::id());
        let own = bind_slot(&name, "command.0").unwrap();
        assert!(own.is_some(), "the private namespace must not see the shared holder");
        drop((held, own));
        // Unusable suffixes fall back to the shared namespace rather than a malformed address.
        for bad in ["", "a b", "x/y", &"z".repeat(65)] {
            assert_eq!(namespace_for(1000, Some(bad)), shared, "{bad:?}");
        }
    }

    #[test]
    fn host_memory_admission_policy_and_missing_metrics() {
        let limits = Limits {
            critical_kib: 512,
            heavy_kib: 1024,
            slots: Some(1),
            auto_max: DEFAULT_AUTO_MAX,
        };
        let sample = |available| {
            Memory::parse(
                &format!("MemAvailable: {available} kB\nSwapFree: 0 kB\n"),
                "some avg10=90.00 avg60=4.00\nfull avg10=0.25 avg60=0.00\n",
            )
        };
        assert_eq!(
            limits.pressure(sample(511), Work::Light),
            Some("memory_critical")
        );
        assert_eq!(
            limits.pressure(sample(512), Work::Engine),
            Some("memory_headroom")
        );
        assert_eq!(
            limits.pressure(sample(1023), Work::Heavy),
            Some("memory_headroom")
        );
        assert_eq!(limits.pressure(sample(1024), Work::Heavy), None);
        assert_eq!(
            limits.pressure(Memory::parse("", "full avg10=10.00 total=0"), Work::Light),
            Some("memory_critical")
        );
        assert_eq!(
            limits.pressure(Memory::parse("MemAvailable: unknown\n", ""), Work::Heavy),
            None
        );
        let swapped = Memory::parse("MemAvailable: 600 kB\nSwapFree: 100 kB\n", "");
        assert_eq!(
            limits.pressure(swapped, Work::Engine),
            Some("memory_headroom")
        );
    }

    #[test]
    fn host_memory_admission_serializes_heavy_commands_and_releases_slots() {
        let limits = Limits {
            critical_kib: 512,
            heavy_kib: 1024,
            slots: Some(1),
            auto_max: DEFAULT_AUTO_MAX,
        };
        let namespace = format!(
            "cortex.test.{}.{}",
            std::process::id(),
            crate::native_effects::identity().unwrap()
        );
        let sample = || Host {
            memory: Memory {
                available_kib: Some(1024),
                ..Memory::default()
            },
            ..Host::default()
        };
        let low = || Host {
            memory: Memory {
                available_kib: Some(32),
                ..Memory::default()
            },
            ..Host::default()
        };
        assert_eq!(
            try_admit(low, limits, Work::Heavy, &namespace)
                .unwrap()
                .err(),
            Some("memory_critical")
        );
        let permit = try_admit(sample, limits, Work::Heavy, &namespace)
            .unwrap()
            .ok()
            .unwrap();
        assert_eq!(
            try_admit(sample, limits, Work::Heavy, &namespace)
                .unwrap()
                .err(),
            Some("heavy_command_slot")
        );
        assert!(try_admit(sample, limits, Work::Light, &namespace)
            .unwrap()
            .is_ok());
        drop(permit);
        assert!(
            eventually(|| try_admit(sample, limits, Work::Heavy, &namespace)
                .unwrap()
                .ok())
            .is_some()
        );
        assert!(
            Work::command(&[
                "bash".into(),
                "-lc".into(),
                "umask 022; timeout 60 ~/.cargo/bin/cargo test -j2".into()
            ]) == Work::Heavy
        );
        assert!(
            Work::command(&["sh".into(), "-c".into(), "sleep 1; printf ok".into()]) == Work::Light
        );
    }

    /// A new budgeted slice waits while the host reports memory pressure for heavy work,
    /// for at most the bound, and starts at once on a host with headroom.
    #[tokio::test]
    async fn a_new_slice_waits_for_memory_headroom_within_a_bound() {
        let limits = Limits {
            critical_kib: 512,
            heavy_kib: 1024,
            slots: Some(1),
            auto_max: DEFAULT_AUTO_MAX,
        };
        let host = |available| Host {
            memory: Memory {
                available_kib: Some(available),
                ..Memory::default()
            },
            ..Host::default()
        };
        let (_keep, cancel) = tokio::sync::watch::channel(false);
        let poll = Duration::from_millis(2);
        // Headroom: no wait is recorded.
        assert_eq!(
            headroom_wait(limits, || host(4096), Duration::from_secs(5), poll, &cancel).await,
            None
        );
        // Pressure that never lifts: the wait ends at its bound with the last reason.
        let started = Instant::now();
        let (waited, reason) =
            headroom_wait(limits, || host(100), Duration::from_millis(40), poll, &cancel)
                .await
                .unwrap();
        assert_eq!(reason, "memory_critical");
        assert!(waited >= Duration::from_millis(40), "{waited:?}");
        assert!(started.elapsed() < Duration::from_secs(5));
        // Pressure that lifts: the slice starts as soon as the host recovers.
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let recovering = || {
            let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            host(if n < 3 { 800 } else { 4096 })
        };
        let (waited, reason) =
            headroom_wait(limits, recovering, Duration::from_secs(5), poll, &cancel)
                .await
                .unwrap();
        assert_eq!(reason, "memory_headroom");
        assert!(waited < Duration::from_secs(5));
        // A cancelled caller stops waiting at once.
        let (stop, cancelled) = tokio::sync::watch::channel(true);
        let began = Instant::now();
        assert!(
            headroom_wait(limits, || host(100), Duration::from_secs(30), poll, &cancelled)
                .await
                .is_some()
        );
        assert!(began.elapsed() < Duration::from_secs(5));
        drop(stop);
    }
}
