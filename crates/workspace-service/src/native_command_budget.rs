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
//! A userspace memory-pressure killer (`systemd-oomd`) kills by signal and does not
//! increment the kernel's `memory.events` counter. Its own decision names the cgroup it
//! acted on, not the member that died, so this host offers no supported identity for the
//! killed process: a SIGKILL of the direct child is never attributed to a userspace
//! killer here and stays an ordinary signal. Memory pressure is never inferred from a
//! measurement or a same-slice event that does not name this child. The settlement
//! decision receives only the audited `Counters` capability (the two kernel counters),
//! never a budget, path or process, and an always-running source check keeps another
//! evidence lookup from being added beside it.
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
        Arc, Mutex,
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

/// The only evidence settlement is allowed to request: one of the kernel's own per-slice
/// counters. The set is closed, so no journal, oomd decision or pressure reading can be
/// named here. A request is recorded before its result exists, so a lookup that finds
/// nothing is still an attempt the mandatory regression can see.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Counter {
    Events,
    Peak,
}

impl Counter {
    fn file(self) -> &'static str {
        match self {
            Counter::Events => "memory.events",
            Counter::Peak => "memory.peak",
        }
    }
}

/// The audited settlement evidence capability. It is the *only* input of the settlement
/// decision: not a budget, path, process or host handle, so the decision has nowhere
/// else to look. The production implementation reads the kernel counters of one slice.
pub(crate) trait Counters {
    fn read(&self, counter: Counter) -> Option<String>;
}

/// The settlement decision, from that capability alone. It requests exactly the two
/// kernel counters, in order, and nothing else.
fn decide(counters: &dyn Counters) -> Outcome {
    let oom_killed = counters
        .read(Counter::Events)
        .is_some_and(|events| oom_kills(&events));
    let peak = counters
        .read(Counter::Peak)
        .and_then(|peak| peak.trim().parse().ok());
    Outcome { oom_killed, peak }
}

/// The production evidence capability: the kernel's own per-slice counter files.
struct SliceCounters<'a> {
    dir: &'a Path,
    /// Records each request, including one whose result is unavailable.
    #[cfg(test)]
    observed: Option<&'a settlement_probe::Observation>,
}

impl Counters for SliceCounters<'_> {
    fn read(&self, counter: Counter) -> Option<String> {
        let value = std::fs::read_to_string(self.dir.join(counter.file())).ok();
        #[cfg(test)]
        if let Some(observed) = self.observed {
            observed.record(counter);
        }
        value
    }
}

/// Test-only observation of the settlement boundary. Each budget invocation owns its
/// read log: no registry correlates one by a name, so a caller holds the exact handle of
/// the invocation it observed. A test fixture supplies its counters directly and reads
/// its own handle.
#[cfg(test)]
pub(crate) mod settlement_probe {
    use super::Counter;
    use std::sync::Mutex;

    /// The ordered kernel counters settlement is allowed to read.
    const EXPECTED: [Counter; 2] = [Counter::Events, Counter::Peak];

    #[derive(Default)]
    struct State {
        reads: Vec<&'static str>,
        /// Index into `EXPECTED` of the read the boundary should make next. A new pair
        /// starts at `memory.events`, so repeated `outcome()` calls stay ordered.
        next: usize,
        violation: Option<String>,
        finalized: Option<Result<Vec<&'static str>, String>>,
    }

    /// One invocation's settlement reads. The fixture uses `exact` to require exactly
    /// the two kernel counters; a real budget may settle more than once.
    pub(crate) struct Observation {
        exact: bool,
        state: Mutex<State>,
    }

    impl Observation {
        pub(crate) fn new(exact: bool) -> Self {
            Self {
                exact,
                state: Mutex::new(State::default()),
            }
        }

        /// Record one request before its result exists. A request outside the current
        /// position of the audited pair is a violation even when it returns nothing.
        pub(crate) fn record(&self, counter: Counter) {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.finalized.is_some() {
                state.violation.get_or_insert_with(|| {
                    format!(
                        "settlement source {:?} read after finalization",
                        counter.file()
                    )
                });
                return;
            }
            state.reads.push(counter.file());
            let expected = EXPECTED[state.next % EXPECTED.len()];
            if counter == expected {
                state.next += 1;
            } else {
                state.violation.get_or_insert_with(|| {
                    format!(
                        "unexpected settlement source {:?}; expected {:?}",
                        counter.file(),
                        expected.file()
                    )
                });
            }
        }

        /// Mark the invocation settled. The result is fail-closed: an unexpected source,
        /// an incomplete pair, or a fixture read that is not exactly the two counters
        /// makes `finish` return an error.
        pub(crate) fn finalize(&self) {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.finalized.is_some() {
                return;
            }
            let result = if let Some(violation) = &state.violation {
                Err(violation.clone())
            } else if state.reads.is_empty() {
                Err("settlement read nothing".to_owned())
            } else if state.next % EXPECTED.len() != 0 {
                Err(format!(
                    "settlement read an incomplete counter pair: {:?}",
                    state.reads
                ))
            } else if self.exact && state.reads != EXPECTED.map(Counter::file) {
                Err(format!(
                    "settlement read {:?}, expected exactly {:?}",
                    state.reads, EXPECTED
                ))
            } else {
                Ok(state.reads.clone())
            };
            state.finalized = Some(result);
        }

        pub(crate) fn finish(&self) -> Result<Vec<&'static str>, String> {
            self.state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .finalized
                .clone()
                .unwrap_or_else(|| {
                    Err("settlement observation was not finalized by Budget::finish".to_owned())
                })
        }

        pub(crate) fn finalized(&self) -> Option<Result<Vec<&'static str>, String>> {
            self.state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .finalized
                .clone()
        }
    }
}

/// Test-only budget whose settlement counters are supplied directly, so the real
/// `Budget::finish` path can be driven deterministically without a host cgroup or user
/// manager. The fixture owns its private ledger and observation; it never calls
/// `acquire`, `busctl`, `join_on_exec`, `kill_cgroup` or `stop_unit`.
#[cfg(test)]
pub(crate) mod settlement_fixture {
    use super::{settlement_probe::Observation, Budget, Counter, Counters, Ledger, Outcome};
    use std::{
        collections::BTreeSet,
        path::PathBuf,
        sync::{Arc, Mutex},
    };

    /// A positive limit, so the fixture is visibly an armed budget and not `None`.
    pub(crate) const LIMIT: u64 = 64 * 1024 * 1024;

    /// The counters this invocation reports at the audited settlement seam. `deny` names
    /// one counter this synthetic host cannot answer; that request is still recorded, so
    /// an unavailable lookup stays an auditable attempt.
    pub(super) struct Source {
        events: String,
        peak: String,
        deny: Option<Counter>,
        observation: Arc<Observation>,
    }

    impl Counters for Source {
        fn read(&self, counter: Counter) -> Option<String> {
            self.observation.record(counter);
            if self.deny == Some(counter) {
                return None;
            }
            match counter {
                Counter::Events => Some(self.events.clone()),
                Counter::Peak => Some(self.peak.clone()),
            }
        }
    }

    impl Source {
        pub(super) fn finalize(&self) {
            self.observation.finalize();
        }
    }

    /// One deterministic invocation-owned budget.
    pub(crate) struct Fixture {
        budget: Budget,
        observation: Arc<Observation>,
    }

    impl Fixture {
        pub(crate) fn new(events: impl Into<String>, peak: impl Into<String>) -> Self {
            Self::with_source(events, peak, None)
        }

        /// A synthetic host that denies one counter. The denied request is recorded like
        /// any other, so the observation can test the capability's deny-and-record path.
        pub(crate) fn denying(counter: Counter) -> Self {
            Self::with_source(
                "low 0\nhigh 0\nmax 4\noom 0\noom_kill 0\n",
                "1048576\n",
                Some(counter),
            )
        }

        fn with_source(
            events: impl Into<String>,
            peak: impl Into<String>,
            deny: Option<Counter>,
        ) -> Self {
            let observation = Arc::new(Observation::new(true));
            let source = Arc::new(Source {
                events: events.into(),
                peak: peak.into(),
                deny,
                observation: observation.clone(),
            });
            // A fixture owns no cgroup: this identity only keys its private ledger, and
            // no fixture path touches the filesystem or the host manager.
            let dir = PathBuf::from("fixture-budget");
            let ledger = Arc::new(Mutex::new(Ledger {
                reserved: LIMIT,
                active: BTreeSet::from([dir.clone()]),
            }));
            let budget = Budget {
                name: "fixture-budget".into(),
                dir,
                limit: LIMIT,
                procs: None,
                created: false,
                ledger: Some(ledger),
                settlement: Some(source),
                observed: None,
            };
            Self {
                budget,
                observation,
            }
        }

        /// A normal command: no kernel OOM and a 1 MiB peak, distinct from the limit.
        pub(crate) fn ordinary() -> Self {
            Self::new("low 0\nhigh 0\nmax 4\noom 0\noom_kill 0\n", "1048576\n")
        }

        /// A command the kernel OOM-killed at a 7 MiB peak.
        pub(crate) fn kernel_oom() -> Self {
            Self::new(
                "low 0\nhigh 9\nmax 9\noom 7\noom_kill 1\noom_group_kill 0\n",
                "7340032\n",
            )
        }

        pub(crate) fn limit(&self) -> u64 {
            LIMIT
        }

        /// The real budget to hand to the production settlement path, plus the
        /// invocation-owned observation to read after that path consumed it.
        pub(crate) fn into_parts(self) -> (Budget, Arc<Observation>) {
            (self.budget, self.observation)
        }

        /// Convenience for a unit test that drives `Budget::finish` directly. The
        /// observation is read only after finish finalized it.
        pub(crate) fn finish(self) -> Result<(Outcome, Vec<&'static str>), String> {
            let (budget, observation) = self.into_parts();
            let outcome = budget.finish();
            let reads = observation.finish()?;
            Ok((outcome, reads))
        }
    }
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
    /// `None` returns memory to the process-global ledger. A test that asserts exact
    /// accounting supplies its own, so a concurrent real budget cannot move the baseline.
    ledger: Option<Arc<Mutex<Ledger>>>,
    /// Test-only deterministic settlement inputs. `None` reads the kernel counters of
    /// `dir`; the fixture supplies only the two ordered counters and rejects any other
    /// source at the audited boundary.
    #[cfg(test)]
    settlement: Option<Arc<settlement_fixture::Source>>,
    /// Test-only observation of this invocation's settlement reads. Real budgets register
    /// it for the caller that parsed the slice; a fixture reads its own handle instead.
    #[cfg(test)]
    observed: Option<Arc<settlement_probe::Observation>>,
}

impl Budget {
    /// The memory limit this command was granted.
    pub(crate) fn limit(&self) -> u64 {
        self.limit
    }

    /// Test-only: this invocation's slice identity and the observation that records its
    /// settlement requests, so a caller binds membership and finalization to this exact
    /// acquisition before the budget moves into settlement.
    #[cfg(test)]
    pub(crate) fn acquisition(&self) -> (&str, Arc<settlement_probe::Observation>) {
        (
            &self.name,
            self.observed
                .clone()
                .expect("an acquired budget owns a settlement observation"),
        )
    }

    /// Make the child enter the slice before it executes anything. The descriptor was
    /// opened here, so the join also works after the child's Landlock ruleset is entered.
    pub(crate) fn join_on_exec(&self, command: &mut tokio::process::Command) {
        let Some(procs) = &self.procs else { return };
        let fd = procs.as_raw_fd();
        // SAFETY: only `write` runs between fork and exec; `0` moves the writer itself.
        unsafe {
            command.pre_exec(move || {
                if libc::write(fd, b"0".as_ptr().cast(), 1) == 1 {
                    Ok(())
                } else {
                    Err(std::io::Error::last_os_error())
                }
            });
        }
    }

    /// The kernel's record for this command so far. The decision is handed only the
    /// audited evidence capability, never this budget, its path or its process, so it
    /// cannot look at any other source.
    pub(crate) fn outcome(&self) -> Outcome {
        #[cfg(test)]
        if let Some(fixture) = &self.settlement {
            return decide(fixture.as_ref());
        }
        let counters = SliceCounters {
            dir: &self.dir,
            #[cfg(test)]
            observed: self.observed.as_deref(),
        };
        decide(&counters)
    }

    /// Settle the command: read the kernel's own record. The direct child's signal is not
    /// rewritten here; only the kernel OOM counter can name an out-of-memory stop. This
    /// consumes the budget and is the only operation that finalizes a test observation.
    pub(crate) fn finish(self) -> Outcome {
        let outcome = self.outcome();
        #[cfg(test)]
        self.finalize_settlement();
        outcome
    }

    #[cfg(test)]
    fn finalize_settlement(&self) {
        if let Some(fixture) = &self.settlement {
            fixture.finalize();
        }
        if let Some(observed) = &self.observed {
            observed.finalize();
        }
    }
}

impl Drop for Budget {
    fn drop(&mut self) {
        if self.created {
            kill_cgroup(&self.dir);
            stop_unit(&self.name);
        }
        let ledger = self.ledger.as_deref().unwrap_or(&LEDGER);
        if let Ok(mut ledger) = ledger.lock() {
            ledger.reserved = ledger.reserved.saturating_sub(self.limit);
            ledger.active.remove(&self.dir);
        }
    }
}

pub(super) fn requires_budget(argv: &[String], group: &str) -> bool {
    use crate::native_resources::Work;

    Work::command(argv) != Work::Light
        && crate::native_command_scope::controller_group(group).is_some()
}

/// A budgeted slice for one verification command, or `None` when the host cannot
/// supply it. The caller decides whether it already has separate placement.
/// Blocking: call from a blocking context.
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
        ledger: None,
        #[cfg(test)]
        settlement: None,
        // Owned by this invocation alone. A caller that wants proof reads this exact
        // handle from the budget; there is no name-keyed registry to look it up later.
        #[cfg(test)]
        observed: Some(Arc::new(settlement_probe::Observation::new(false))),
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

/// Test-only stand-in for an acquisition whose child never joined: it owns a slice name
/// and an invocation-owned observation but no `cgroup.procs` descriptor. It is the
/// always-running negative control for the membership oracle and needs no user manager
/// or cgroup; its settlement reads an uncreated path and records the unavailable pair.
#[cfg(test)]
pub(crate) fn unjoined_invocation() -> (Budget, Arc<settlement_probe::Observation>) {
    let name = format!(
        "{PREFIX}{}x{}.slice",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    );
    let observation = Arc::new(settlement_probe::Observation::new(false));
    let dir = std::env::temp_dir().join("cortex-unjoined-invocation");
    let budget = Budget {
        name,
        dir: dir.clone(),
        limit: settlement_fixture::LIMIT,
        procs: None,
        created: false,
        ledger: Some(Arc::new(Mutex::new(Ledger {
            reserved: settlement_fixture::LIMIT,
            active: BTreeSet::from([dir]),
        }))),
        settlement: None,
        observed: Some(observation.clone()),
    };
    (budget, observation)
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
pub(crate) fn oom_notice(outcome: &Outcome, limit: u64) -> String {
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
            &Outcome {
                oom_killed: true,
                peak: Some(14_000_000_000),
                ..Outcome::default()
            },
            16_000_000_000,
        );
        assert!(
            notice.contains("14.0 GB of a 16.0 GB budget")
                && notice.contains("service kept running")
        );
        assert!(
            oom_notice(&Outcome::default(), 2_000_000_000).contains("2.0 GB of a 2.0 GB budget")
        );
    }

    #[test]
    fn only_heavy_or_unclassified_local_checks_in_the_controller_require_a_budget() {
        let heavy = ["cargo".into(), "test".into()];
        let light = ["git".into(), "status".into()];
        let unknown = ["./check".into()];
        let managed = "/app.slice/cortex-workspace.service";
        assert!(requires_budget(&heavy, managed));
        assert!(requires_budget(&unknown, managed));
        assert!(!requires_budget(&light, managed));
        assert!(!requires_budget(&heavy, "/app.slice/check-jobs.scope"));
    }

    #[tokio::test]
    async fn a_failed_budget_join_refuses_exec() {
        let (mut budget, _) = settlement_fixture::Fixture::ordinary().into_parts();
        budget.procs = Some(OpenOptions::new().write(true).open("/dev/full").unwrap());
        let mut command = tokio::process::Command::new("/bin/true");
        budget.join_on_exec(&mut command);
        let error = command.spawn().expect_err("the executable must not start");
        assert_eq!(error.raw_os_error(), Some(libc::ENOSPC));
    }

    /// The ledger is one process-global value: every test below that takes a real budget
    /// holds this lock for its whole body, so parallel tests of this module never see each
    /// other's reservations. (`settle_all` kills every active slice, which would otherwise
    /// end another test's command without an out-of-memory stop.) The exact-accounting
    /// test uses a private ledger instead and needs no lock.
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

    /// The drop accounting is checked against a private ledger, so another test's real
    /// budget in the process-global `LEDGER` can never move the exact baseline.
    #[test]
    fn dropping_a_budget_returns_its_memory_to_its_ledger() {
        let dir = std::env::temp_dir().join(format!("budget-ledger-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("cgroup.kill"), "").unwrap();
        let ledger = Arc::new(Mutex::new(Ledger {
            reserved: 123,
            active: BTreeSet::from([dir.clone()]),
        }));
        let budget = Budget {
            name: "cortexverify0x0.slice".into(),
            dir: dir.clone(),
            limit: 123,
            procs: None,
            created: false,
            ledger: Some(ledger.clone()),
            settlement: None,
            observed: None,
        };
        drop(budget);
        assert_eq!(ledger.lock().unwrap().reserved, 0);
        assert!(!ledger.lock().unwrap().active.contains(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A fixture budget is a real `Budget` whose settlement decision goes through the
    /// production `finish` path; it never acquires, joins or stops a host cgroup.
    #[test]
    fn the_fixture_settles_an_ordinary_command_through_finish() {
        let (outcome, reads) = settlement_fixture::Fixture::ordinary()
            .finish()
            .expect("the fixture settlement must read both kernel counters");
        assert_eq!(
            outcome,
            Outcome {
                oom_killed: false,
                peak: Some(1_048_576),
            }
        );
        assert_eq!(reads, ["memory.events", "memory.peak"]);
    }

    #[test]
    fn the_fixture_settles_a_kernel_oom_through_finish() {
        let (outcome, reads) = settlement_fixture::Fixture::kernel_oom()
            .finish()
            .expect("the fixture settlement must read both kernel counters");
        assert_eq!(
            outcome,
            Outcome {
                oom_killed: true,
                peak: Some(7_340_032),
            }
        );
        assert_eq!(reads, ["memory.events", "memory.peak"]);
    }

    #[test]
    fn the_fixture_budget_is_armed_and_never_touches_a_host_cgroup() {
        let fixture = settlement_fixture::Fixture::ordinary();
        assert_eq!(fixture.limit(), settlement_fixture::LIMIT);
        let (budget, observation) = fixture.into_parts();
        assert_eq!(budget.limit(), settlement_fixture::LIMIT);
        assert!(
            budget.settlement.is_some(),
            "the fixture owns its settlement inputs"
        );
        assert!(!budget.created, "a fixture never allocates a cgroup");
        assert!(budget.procs.is_none(), "a fixture never joins a cgroup");
        assert!(
            budget.observed.is_none(),
            "a fixture is not a real acquisition"
        );
        let ledger = budget
            .ledger
            .clone()
            .expect("the fixture owns a private ledger");
        assert_eq!(
            ledger.lock().unwrap().reserved,
            settlement_fixture::LIMIT,
            "the fixture holds its own reservation"
        );
        let outcome = budget.finish();
        assert_eq!(
            outcome,
            Outcome {
                oom_killed: false,
                peak: Some(1_048_576),
            }
        );
        assert_eq!(
            ledger.lock().unwrap().reserved,
            0,
            "finish and drop return the private reservation"
        );
        assert!(ledger.lock().unwrap().active.is_empty());
        assert_eq!(
            observation
                .finish()
                .expect("finish finalizes the observation"),
            ["memory.events", "memory.peak"]
        );
    }

    /// `outcome()` alone reads the counters but does not settle the invocation; only the
    /// consuming `finish()` finalizes it. This is how the fixture cannot stand in for an
    /// unbudgeted run or pass on zero reads.
    #[test]
    fn finish_is_what_consumes_the_fixture_observation() {
        let fixture = settlement_fixture::Fixture::ordinary();
        let (budget, observation) = fixture.into_parts();
        assert!(!budget.outcome().oom_killed);
        assert!(
            observation
                .finish()
                .expect_err("outcome alone must not finalize settlement")
                .contains("not finalized"),
            "an unfinalized observation is rejected"
        );
    }

    /// The real production reader, not a fake, over disposable counter files: it issues
    /// exactly the two approved counters in order, and a counter this fixture does not
    /// provide is an unavailable result rather than a dropped read. The observer records
    /// only the approved pair, so an extra read is caught by the source allowlist.
    #[test]
    fn the_real_reader_records_the_approved_pair_when_a_counter_is_missing() {
        let dir = std::env::temp_dir().join(format!("budget-reader-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("memory.events"), "oom_kill 1\noom_group_kill 0\n").unwrap();
        // memory.peak is deliberately absent: the approved read still happens.
        let observation = settlement_probe::Observation::new(true);
        let counters = SliceCounters {
            dir: &dir,
            observed: Some(&observation),
        };
        let outcome = decide(&counters);
        observation.finalize();
        assert!(outcome.oom_killed, "the kernel OOM counter is parsed");
        assert_eq!(
            outcome.peak, None,
            "a missing counter is an unavailable result, not a dropped read"
        );
        assert_eq!(
            observation
                .finish()
                .expect("the reader issued exactly the two ordered counters"),
            ["memory.events", "memory.peak"]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The capability denies a counter this synthetic host cannot answer, but records the
    /// request: the ordered pair is still named, while the outcome carries no peak. An
    /// unavailable evidence lookup is never silently dropped.
    #[test]
    fn the_capability_records_a_request_it_denies() {
        let (budget, observation) =
            settlement_fixture::Fixture::denying(Counter::Peak).into_parts();
        assert_eq!(
            budget.finish(),
            Outcome {
                oom_killed: false,
                peak: None,
            }
        );
        assert_eq!(
            observation
                .finish()
                .expect("a denied request is still recorded"),
            ["memory.events", "memory.peak"]
        );
    }

    /// An extra lookup after the audited pair, whose result is never used, is recorded and
    /// makes the observation fail even though both good reads happened.
    #[test]
    fn an_extra_request_without_a_result_fails_the_observation() {
        let observation = settlement_probe::Observation::new(true);
        observation.record(Counter::Events);
        observation.record(Counter::Peak);
        observation.record(Counter::Events);
        observation.finalize();
        let error = observation
            .finish()
            .expect_err("an extra lookup is a violation");
        assert!(error.contains("incomplete counter pair"), "{error}");
    }

    /// Two fixtures own separate observations and ledgers: settling one never
    /// finalizes, perturbs or reads the other invocation's settlement.
    #[test]
    fn fixtures_own_isolated_per_run_observations_and_ledgers() {
        let first = settlement_fixture::Fixture::ordinary();
        let second = settlement_fixture::Fixture::kernel_oom();
        let (first_budget, first_observation) = first.into_parts();
        let (second_budget, second_observation) = second.into_parts();
        let first_ledger = first_budget
            .ledger
            .clone()
            .expect("the first fixture owns a private ledger");
        let second_ledger = second_budget
            .ledger
            .clone()
            .expect("the second fixture owns a private ledger");
        // Settle the kernel-OOM invocation first: the ordinary invocation must stay
        // unsettled, with its own reservation, until its own finish runs.
        assert_eq!(
            second_budget.finish(),
            Outcome {
                oom_killed: true,
                peak: Some(7_340_032),
            }
        );
        assert!(
            first_observation.finalized().is_none(),
            "the second fixture must not finalize the first observation"
        );
        assert_eq!(
            first_ledger.lock().unwrap().reserved,
            settlement_fixture::LIMIT
        );
        assert_eq!(second_ledger.lock().unwrap().reserved, 0);
        assert_eq!(
            first_budget.finish(),
            Outcome {
                oom_killed: false,
                peak: Some(1_048_576),
            }
        );
        assert_eq!(
            first_observation
                .finish()
                .expect("the first finish finalizes its own observation"),
            ["memory.events", "memory.peak"]
        );
        assert_eq!(
            second_observation
                .finish()
                .expect("the second finish finalizes its own observation"),
            ["memory.events", "memory.peak"]
        );
        assert_eq!(first_ledger.lock().unwrap().reserved, 0);
        assert!(first_ledger.lock().unwrap().active.is_empty());
        assert!(second_ledger.lock().unwrap().active.is_empty());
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

#[cfg(test)]
mod settlement_source_guard {
    //! A fail-closed, test-only syntax allowlist for the settlement evidence path.
    //!
    //! This is a regression guard over one deliberately small, closed production path, not a
    //! security sandbox: the runtime receipt assertions are the separate oracle. It parses the
    //! compiled source of the verifier's settlement caller (run_verifier_settle, from its
    //! capture call through the receipt it builds), the budget's outcome/finish, the closed
    //! decision decide, the production counter reader SliceCounters::read, and the two
    //! local helpers that reader reaches (Counter::file and the kernel-OOM parser oom_kills).
    //! Every statement, expression, binding, receiver, argument and macro body must match the
    //! approved shape exactly; anything else fails, so an extra lookup - direct or through a
    //! helper - cannot be added beside the two audited counter reads.
    //!
    //! Macro bodies cannot be pattern-matched structurally without reimplementing Rust, so each
    //! approved macro body is admitted by exact token equality: one inserted token fails.

    use syn::{
        Attribute, BinOp, Expr, FieldValue, FnArg, GenericArgument, ImplItem, Item, ItemFn, Lit,
        Member, Pat, PathArguments, ReturnType, Stmt, Type, TypeParamBound, UseTree,
    };

    type Checked = Result<(), String>;

    pub fn require_approved(budget_source: &str, effects_source: &str) -> Checked {
        let budget = parse("native_command_budget.rs", budget_source);
        let effects = parse("native_effects.rs", effects_source);

        check_fn(
            "native_command_budget.rs:fn decide",
            top_fn(&budget, "decide")?,
            false,
            false,
            &["counters: &dyn Counters"],
            "Outcome",
            &decide_steps(),
        )?;

        check_fn(
            "native_command_budget.rs:SliceCounters::read",
            impl_method(&budget, "SliceCounters", Some("Counters"), "read")?,
            false,
            false,
            &["&self", "counter: Counter"],
            "Option<String>",
            &reader_steps(),
        )?;

        check_fn(
            "native_command_budget.rs:fn oom_kills",
            top_fn(&budget, "oom_kills")?,
            false,
            false,
            &["events: &str"],
            "bool",
            &oom_kills_steps(),
        )?;

        check_fn(
            "native_command_budget.rs:Counter::file",
            impl_method(&budget, "Counter", None, "file")?,
            false,
            false,
            &["self"],
            "&'static str",
            &counter_file_steps(),
        )?;

        check_fn(
            "native_command_budget.rs:Budget::outcome",
            impl_method(&budget, "Budget", None, "outcome")?,
            false,
            false,
            &["&self"],
            "Outcome",
            &outcome_steps(),
        )?;

        check_fn(
            "native_command_budget.rs:Budget::finish",
            impl_method(&budget, "Budget", None, "finish")?,
            false,
            false,
            &["self"],
            "Outcome",
            &finish_steps(),
        )?;

        check_fn(
            "native_command_budget.rs:Budget::finalize_settlement",
            impl_method(&budget, "Budget", None, "finalize_settlement")?,
            false,
            true,
            &["&self"],
            "",
            &finalize_steps(),
        )?;

        check_fn(
            "native_effects.rs:fn run_verifier_settle",
            top_fn(&effects, "run_verifier_settle")?,
            true,
            false,
            &[
                "mut command: Command",
                "root: PathBuf",
                "argv: &[String]",
                "cancel: tokio::sync::watch::Receiver<bool>",
                "deadline: Duration",
                "shutdown: Option<tokio::sync::watch::Receiver<bool>>",
                "headroom: Option<(Duration, &'static str)>",
                "budget: Option<crate::native_command_budget::Budget>",
            ],
            "CoreResult<Value>",
            &settle_steps(),
        )?;

        check_handoff(&effects)
    }

    /// The production entry hands the exact acquired budget to the settlement path as the last
    /// thing it does; nothing may follow or replace that handoff.
    fn check_handoff(effects: &syn::File) -> Checked {
        for (name, placement) in [
            ("run_verifier", "VerifierPlacement::Local"),
            ("run_container_verifier", "VerifierPlacement::Container"),
        ] {
            check_fn(
                &format!("native_effects.rs:fn {name}"),
                top_fn(effects, name)?,
                true,
                false,
                &[
                    "command: Command",
                    "root: PathBuf",
                    "argv: &[String]",
                    "cancel: tokio::sync::watch::Receiver<bool>",
                    "deadline: Duration",
                ],
                "CoreResult<Value>",
                &[Step::Tail(await_(call(
                    path("run_verifier_with_placement"),
                    vec![
                        local("command"),
                        local("root"),
                        local("argv"),
                        local("cancel"),
                        local("deadline"),
                        path(placement),
                    ],
                )))],
            )?;
        }
        let run = top_fn(effects, "run_verifier_with_placement")?;
        let at = "native_effects.rs:fn run_verifier_with_placement";
        let Some(Stmt::Expr(tail, None)) = run.block.stmts.last() else {
            return Err(format!(
                "{at}: the settlement handoff must be the tail expression"
            ));
        };
        expect(
            &format!("{at}: settlement handoff"),
            tail,
            &await_(call(
                path("run_verifier_settle"),
                vec![
                    local("command"),
                    local("root"),
                    local("argv"),
                    local("cancel"),
                    local("deadline"),
                    local("shutdown"),
                    local("headroom"),
                    local("budget"),
                ],
            )),
        )
    }

    // ---------------------------------------------------------------- approved shapes

    fn decide_steps() -> Vec<Step> {
        vec![
            Step::Let {
                name: "oom_killed",
                mutable: false,
                value: method(
                    method(local("counters"), "read", vec![path("Counter::Events")]),
                    "is_some_and",
                    vec![closure(
                        &["events"],
                        false,
                        call(path("oom_kills"), vec![reference(local("events"))]),
                    )],
                ),
            },
            Step::Let {
                name: "peak",
                mutable: false,
                value: method(
                    method(local("counters"), "read", vec![path("Counter::Peak")]),
                    "and_then",
                    vec![closure(
                        &["peak"],
                        false,
                        method(
                            method(method(local("peak"), "trim", vec![]), "parse", vec![]),
                            "ok",
                            vec![],
                        ),
                    )],
                ),
            },
            Step::Tail(shape_struct(
                "Outcome",
                vec![
                    sf("oom_killed", false, local("oom_killed")),
                    sf("peak", false, local("peak")),
                ],
            )),
        ]
    }

    fn counter_file_steps() -> Vec<Step> {
        vec![Step::Tail(Shape::Match(
            Box::new(local("self")),
            vec![
                arm("Counter::Events", None, Shape::Str("memory.events")),
                arm("Counter::Peak", None, Shape::Str("memory.peak")),
            ],
        ))]
    }

    fn reader_steps() -> Vec<Step> {
        vec![
            Step::Let {
                name: "value",
                mutable: false,
                value: method(
                    call(
                        path("std::fs::read_to_string"),
                        vec![method(
                            field(local("self"), "dir"),
                            "join",
                            vec![method(local("counter"), "file", vec![])],
                        )],
                    ),
                    "ok",
                    vec![],
                ),
            },
            Step::IfLet {
                pattern: "Some(observed)",
                test_only: true,
                scrutinee: field(local("self"), "observed"),
                then: vec![Step::Expr(method(
                    local("observed"),
                    "record",
                    vec![local("counter")],
                ))],
            },
            Step::Tail(local("value")),
        ]
    }

    fn oom_kills_steps() -> Vec<Step> {
        vec![Step::Tail(method(
            method(local("events"), "lines", vec![]),
            "any",
            vec![closure(
                &["line"],
                false,
                Shape::Block(vec![
                    Step::Let {
                        name: "words",
                        mutable: true,
                        value: method(local("line"), "split_whitespace", vec![]),
                    },
                    Step::Tail(Shape::Macro("matches", MATCHES_TOKENS)),
                ]),
            )],
        ))]
    }

    fn outcome_steps() -> Vec<Step> {
        vec![
            Step::IfLet {
                pattern: "Some(fixture)",
                test_only: true,
                scrutinee: reference(field(local("self"), "settlement")),
                then: vec![Step::Expr(Shape::Return(Box::new(call(
                    path("decide"),
                    vec![method(local("fixture"), "as_ref", vec![])],
                ))))],
            },
            Step::Let {
                name: "counters",
                mutable: false,
                value: shape_struct(
                    "SliceCounters",
                    vec![
                        sf("dir", false, reference(field(local("self"), "dir"))),
                        sf(
                            "observed",
                            true,
                            method(field(local("self"), "observed"), "as_deref", vec![]),
                        ),
                    ],
                ),
            },
            Step::Tail(call(path("decide"), vec![reference(local("counters"))])),
        ]
    }

    fn finish_steps() -> Vec<Step> {
        vec![
            Step::Let {
                name: "outcome",
                mutable: false,
                value: method(local("self"), "outcome", vec![]),
            },
            Step::TestOnlyExpr(method(local("self"), "finalize_settlement", vec![])),
            Step::Tail(local("outcome")),
        ]
    }

    fn finalize_steps() -> Vec<Step> {
        vec![
            Step::IfLet {
                pattern: "Some(fixture)",
                test_only: false,
                scrutinee: reference(field(local("self"), "settlement")),
                then: vec![Step::Expr(method(local("fixture"), "finalize", vec![]))],
            },
            Step::IfLet {
                pattern: "Some(observed)",
                test_only: false,
                scrutinee: reference(field(local("self"), "observed")),
                then: vec![Step::Expr(method(local("observed"), "finalize", vec![]))],
            },
        ]
    }

    fn settle_steps() -> Vec<Step> {
        vec![
            Step::Use("crate::native_driver::verification::SERVICE_STOPPED"),
            Step::IfLet {
                pattern: "Some(budget)",
                test_only: false,
                scrutinee: reference(local("budget")),
                then: vec![Step::Expr(method(
                    local("budget"),
                    "join_on_exec",
                    vec![mut_reference(local("command"))],
                ))],
            },
            Step::Let {
                name: "limit",
                mutable: false,
                value: method(
                    method(local("budget"), "as_ref", vec![]),
                    "map",
                    vec![closure(
                        &["budget"],
                        false,
                        method(local("budget"), "limit", vec![]),
                    )],
                ),
            },
            Step::Let {
                name: "result",
                mutable: false,
                value: await_(call(
                    path("capture_with_shutdown"),
                    vec![
                        local("command"),
                        local("deadline"),
                        local("cancel"),
                        path("OUTPUT"),
                        call(path("is_test_fast"), vec![local("argv")]),
                        local("shutdown"),
                    ],
                )),
            },
            Step::Let {
                name: "outcome",
                mutable: false,
                value: Shape::Match(
                    Box::new(local("budget")),
                    vec![
                        arm(
                            "Some(budget)",
                            None,
                            method(
                                await_(call(
                                    path("tokio::task::spawn_blocking"),
                                    vec![closure(
                                        &[],
                                        true,
                                        method(local("budget"), "finish", vec![]),
                                    )],
                                )),
                                "ok",
                                vec![],
                            ),
                        ),
                        arm("None", None, path("None")),
                    ],
                ),
            },
            Step::Let {
                name: "oom",
                mutable: false,
                value: method(
                    method(local("outcome"), "as_ref", vec![]),
                    "filter",
                    vec![closure(
                        &["outcome"],
                        false,
                        field(local("outcome"), "oom_killed"),
                    )],
                ),
            },
            Step::Let {
                name: "receipt",
                mutable: false,
                value: Shape::Match(
                    Box::new(local("result")),
                    vec![
                        arm(
                            "Ok(o)",
                            None,
                            Shape::Block(vec![
                                Step::Let {
                                    name: "stderr",
                                    mutable: true,
                                    value: method(
                                        call(
                                            path("String::from_utf8_lossy"),
                                            vec![reference(field(local("o"), "stderr"))],
                                        ),
                                        "into_owned",
                                        vec![],
                                    ),
                                },
                                Step::Let {
                                    name: "failure",
                                    mutable: true,
                                    value: field(local("o"), "failure"),
                                },
                                Step::Let {
                                    name: "complete",
                                    mutable: false,
                                    value: Shape::And(
                                        Box::new(field(local("o"), "complete")),
                                        Box::new(method(local("oom"), "is_none", vec![])),
                                    ),
                                },
                                Step::IfLet {
                                    pattern: "Some(outcome)",
                                    test_only: false,
                                    scrutinee: local("oom"),
                                    then: vec![
                                        Step::Expr(method(
                                            local("stderr"),
                                            "push_str",
                                            vec![reference(call(
                                                path("crate::native_command_budget::oom_notice"),
                                                vec![
                                                    local("outcome"),
                                                    method(
                                                        local("limit"),
                                                        "unwrap_or_default",
                                                        vec![],
                                                    ),
                                                ],
                                            ))],
                                        )),
                                        Step::Assign {
                                            target: local("failure"),
                                            value: call(
                                                path("Some"),
                                                vec![Shape::Str("command_out_of_memory")],
                                            ),
                                        },
                                    ],
                                },
                                Step::Let {
                                    name: "observation",
                                    mutable: true,
                                    value: Shape::Macro("json", JSON_RECEIPT),
                                },
                                Step::IfLet {
                                    pattern: "Some((waited, reason))",
                                    test_only: false,
                                    scrutinee: local("headroom"),
                                    then: vec![Step::Assign {
                                        target: index(
                                            local("observation"),
                                            Shape::Str("memory_wait"),
                                        ),
                                        value: Shape::Macro("json", JSON_WAIT),
                                    }],
                                },
                                Step::If {
                                    condition: not(method(
                                        field(local("o"), "test_fast_failures"),
                                        "is_empty",
                                        vec![],
                                    )),
                                    then: vec![Step::Assign {
                                        target: index(
                                            local("observation"),
                                            Shape::Str("test_fast_failures"),
                                        ),
                                        value: Shape::Macro("json", JSON_TEST_FAST),
                                    }],
                                },
                                Step::If {
                                    condition: not(method(
                                        field(local("o"), "restart_failures"),
                                        "is_empty",
                                        vec![],
                                    )),
                                    then: vec![Step::Assign {
                                        target: index(
                                            local("observation"),
                                            Shape::Str("restart_failures"),
                                        ),
                                        value: Shape::Macro("json", JSON_RESTART),
                                    }],
                                },
                                Step::Tail(local("observation")),
                            ]),
                        ),
                        arm(
                            "Err(e)",
                            Some(Shape::Eq(
                                Box::new(method(local("e"), "code", vec![])),
                                Box::new(path("SERVICE_STOPPED")),
                            )),
                            Shape::Return(Box::new(call(path("Err"), vec![local("e")]))),
                        ),
                        arm(
                            "Err(e)",
                            None,
                            Shape::Block(vec![Step::Tail(Shape::Macro("json", JSON_ERROR))]),
                        ),
                    ],
                ),
            },
            Step::Tail(call(path("Ok"), vec![Shape::Macro("json", JSON_TAIL)])),
        ]
    }

    // Exact token streams of the approved macro bodies (canonical TokenStream text).
    const MATCHES_TOKENS: &str = r#"(words . next () , words . next () . and_then (| n | n . parse ::< u64 > () . ok ())) , (Some ("oom_kill" | "oom_group_kill") , Some (count)) if count > 0"#;
    const JSON_RECEIPT: &str = r#"{ "complete" : complete , "exit_code" : o . code , "output_truncated" : o . truncated , "failure" : failure , "signal" : o . signal , "stdout" : String :: from_utf8_lossy (& o . stdout) , "stderr" : stderr }"#;
    const JSON_WAIT: &str = r#"{ "waited_ms" : waited . as_millis () as u64 , "reason" : reason }"#;
    const JSON_TEST_FAST: &str = r#"o . test_fast_failures"#;
    const JSON_RESTART: &str = r#"o . restart_failures"#;
    const JSON_ERROR: &str = r#"{ "complete" : false , "exit_code" : null , "output_truncated" : false , "failure" : e . code () }"#;
    const JSON_TAIL: &str = r#"{ "tool_call_ref" : format ! ("native-command:{}" , identity () ?) , "argv" : argv , "cwd" : root , "profile" : "native-readonly-landlock" , "observation" : receipt }"#;

    // ---------------------------------------------------------------- matcher machinery

    pub enum Shape {
        Path(&'static str),
        Local(&'static str),
        Str(&'static str),
        Field(Box<Shape>, &'static str),
        Index(Box<Shape>, Box<Shape>),
        Call(Box<Shape>, Vec<Shape>),
        Method(Box<Shape>, &'static str, Vec<Shape>),
        Await(Box<Shape>),
        Ref(Box<Shape>),
        MutRef(Box<Shape>),
        Not(Box<Shape>),
        Closure {
            params: &'static [&'static str],
            moves: bool,
            body: Box<Shape>,
        },
        Block(Vec<Step>),
        Struct {
            name: &'static str,
            fields: Vec<StructField>,
        },
        Match(Box<Shape>, Vec<ArmSpec>),
        Macro(&'static str, &'static str),
        And(Box<Shape>, Box<Shape>),
        Eq(Box<Shape>, Box<Shape>),
        Return(Box<Shape>),
    }

    pub struct StructField {
        name: &'static str,
        test_only: bool,
        value: Shape,
    }

    pub struct ArmSpec {
        pattern: &'static str,
        guard: Option<Shape>,
        body: Shape,
    }

    pub enum Step {
        Let {
            name: &'static str,
            mutable: bool,
            value: Shape,
        },
        Assign {
            target: Shape,
            value: Shape,
        },
        Expr(Shape),
        TestOnlyExpr(Shape),
        If {
            condition: Shape,
            then: Vec<Step>,
        },
        IfLet {
            pattern: &'static str,
            test_only: bool,
            scrutinee: Shape,
            then: Vec<Step>,
        },
        Tail(Shape),
        Use(&'static str),
    }

    fn path(value: &'static str) -> Shape {
        Shape::Path(value)
    }

    fn local(name: &'static str) -> Shape {
        Shape::Local(name)
    }

    fn field(base: Shape, name: &'static str) -> Shape {
        Shape::Field(Box::new(base), name)
    }

    fn index(base: Shape, index: Shape) -> Shape {
        Shape::Index(Box::new(base), Box::new(index))
    }

    fn call(callee: Shape, args: Vec<Shape>) -> Shape {
        Shape::Call(Box::new(callee), args)
    }

    fn method(receiver: Shape, name: &'static str, args: Vec<Shape>) -> Shape {
        Shape::Method(Box::new(receiver), name, args)
    }

    fn await_(base: Shape) -> Shape {
        Shape::Await(Box::new(base))
    }

    fn reference(base: Shape) -> Shape {
        Shape::Ref(Box::new(base))
    }

    fn mut_reference(base: Shape) -> Shape {
        Shape::MutRef(Box::new(base))
    }

    fn not(base: Shape) -> Shape {
        Shape::Not(Box::new(base))
    }

    fn closure(params: &'static [&'static str], moves: bool, body: Shape) -> Shape {
        Shape::Closure {
            params,
            moves,
            body: Box::new(body),
        }
    }

    fn shape_struct(name: &'static str, fields: Vec<StructField>) -> Shape {
        Shape::Struct { name, fields }
    }

    fn sf(name: &'static str, test_only: bool, value: Shape) -> StructField {
        StructField {
            name,
            test_only,
            value,
        }
    }

    fn arm(pattern: &'static str, guard: Option<Shape>, body: Shape) -> ArmSpec {
        ArmSpec {
            pattern,
            guard,
            body,
        }
    }

    fn bare(expr: &Expr) -> &Expr {
        let mut expr = expr;
        while let Expr::Paren(paren) = expr {
            expr = &paren.expr;
        }
        expr
    }

    fn expect(at: &str, expr: &Expr, shape: &Shape) -> Checked {
        let expr = bare(expr);
        match shape {
            Shape::Path(want) => match expr {
                Expr::Path(p) if p.qself.is_none() && render_path(&p.path) == *want => Ok(()),
                _ => Err(mismatch(at, &format!("the path '{want}'"), expr)),
            },
            Shape::Local(name) => match expr {
                Expr::Path(p)
                    if p.qself.is_none()
                        && p.path.segments.len() == 1
                        && p.path.segments[0].ident == *name =>
                {
                    Ok(())
                }
                _ => Err(mismatch(at, &format!("the binding '{name}'"), expr)),
            },
            Shape::Str(want) => match expr {
                Expr::Lit(lit) => match &lit.lit {
                    Lit::Str(value) if value.value() == *want => Ok(()),
                    _ => Err(mismatch(at, &format!("the string {want:?}"), expr)),
                },
                _ => Err(mismatch(at, &format!("the string {want:?}"), expr)),
            },
            Shape::Field(base, name) => match expr {
                Expr::Field(value) => match &value.member {
                    Member::Named(member) if member == *name => {
                        expect(&format!("{at}: field '{name}' base"), &value.base, base)
                    }
                    _ => Err(mismatch(at, &format!("the field '{name}'"), expr)),
                },
                _ => Err(mismatch(at, &format!("the field '{name}'"), expr)),
            },
            Shape::Index(base, key) => match expr {
                Expr::Index(value) => {
                    expect(&format!("{at}: index base"), &value.expr, base)?;
                    expect(&format!("{at}: index key"), &value.index, key)
                }
                _ => Err(mismatch(at, "an index expression", expr)),
            },
            Shape::Call(callee, args) => match expr {
                Expr::Call(value) => {
                    expect(&format!("{at}: callee"), &value.func, callee)?;
                    expect_args(at, &value.args, args)
                }
                _ => Err(mismatch(at, "an approved call", expr)),
            },
            Shape::Method(receiver, name, args) => match expr {
                Expr::MethodCall(value) if value.method == *name && value.turbofish.is_none() => {
                    expect(
                        &format!("{at}: '.{name}' receiver"),
                        &value.receiver,
                        receiver,
                    )?;
                    expect_args(at, &value.args, args)
                }
                _ => Err(mismatch(
                    at,
                    &format!("the method call '.{name}(..)'"),
                    expr,
                )),
            },
            Shape::Await(base) => match expr {
                Expr::Await(value) => {
                    expect(&format!("{at}: awaited expression"), &value.base, base)
                }
                _ => Err(mismatch(at, "an awaited expression", expr)),
            },
            Shape::Ref(base) | Shape::MutRef(base) => match expr {
                Expr::Reference(value) => {
                    let mutable = matches!(shape, Shape::MutRef(_));
                    if value.mutability.is_some() != mutable {
                        return Err(mismatch(at, "a reference of the approved mutability", expr));
                    }
                    expect(&format!("{at}: referenced expression"), &value.expr, base)
                }
                _ => Err(mismatch(at, "a reference", expr)),
            },
            Shape::Not(base) => match expr {
                Expr::Unary(value) if matches!(value.op, syn::UnOp::Not(_)) => {
                    expect(&format!("{at}: negated expression"), &value.expr, base)
                }
                _ => Err(mismatch(at, "a negated expression", expr)),
            },
            Shape::Closure {
                params,
                moves,
                body,
            } => match expr {
                Expr::Closure(value) => {
                    if value.capture.is_some() != *moves
                        || value.asyncness.is_some()
                        || value.movability.is_some()
                        || !matches!(value.output, ReturnType::Default)
                    {
                        return Err(mismatch(at, "a closure of the approved form", expr));
                    }
                    let names: Vec<String> = value.inputs.iter().map(render_pat).collect();
                    let want: Vec<String> = params.iter().map(|p| (*p).to_owned()).collect();
                    if names != want {
                        return Err(format!(
                            "{at}: approved closure parameters {want:?}, found {names:?}"
                        ));
                    }
                    expect(&format!("{at}: closure body"), &value.body, body)
                }
                _ => Err(mismatch(at, "a closure", expr)),
            },
            Shape::Block(steps) => match expr {
                Expr::Block(value) if value.label.is_none() => {
                    check_steps(&format!("{at}: block"), &value.block, steps)
                }
                _ => Err(mismatch(at, "a block of approved statements", expr)),
            },
            Shape::Struct { name, fields } => match expr {
                Expr::Struct(value)
                    if value.qself.is_none()
                        && render_path(&value.path) == *name
                        && value.dot2_token.is_none()
                        && value.rest.is_none() =>
                {
                    expect_fields(at, &value.fields, fields)
                }
                _ => Err(mismatch(
                    at,
                    &format!("the struct literal '{name} {{ .. }}'"),
                    expr,
                )),
            },
            Shape::Match(scrutinee, arms) => match expr {
                Expr::Match(value) => {
                    expect(&format!("{at}: scrutinee"), &value.expr, scrutinee)?;
                    if value.arms.len() != arms.len() {
                        return Err(format!(
                            "{at}: approved {} match arm(s), found {}",
                            arms.len(),
                            value.arms.len()
                        ));
                    }
                    for (index, (found, want)) in value.arms.iter().zip(arms).enumerate() {
                        let at = format!("{at}: match arm {}", index + 1);
                        if !code_attrs(&found.attrs).is_empty() {
                            return Err(format!("{at}: unapproved attribute on a match arm"));
                        }
                        let pattern = render_pat(&found.pat);
                        if pattern != want.pattern {
                            return Err(format!(
                                "{at}: approved pattern {:?}, found {pattern:?}",
                                want.pattern
                            ));
                        }
                        match (&found.guard, &want.guard) {
                            (None, None) => {}
                            (Some((_, guard)), Some(shape)) => {
                                expect(&format!("{at}: guard"), guard, shape)?;
                            }
                            _ => return Err(format!("{at}: unapproved guard presence")),
                        }
                        expect(&format!("{at}: body"), &found.body, &want.body)?;
                    }
                    Ok(())
                }
                _ => Err(mismatch(at, "a match", expr)),
            },
            Shape::Macro(name, tokens) => match expr {
                Expr::Macro(value)
                    if value.mac.path.is_ident(name)
                        && matches!(value.mac.delimiter, syn::MacroDelimiter::Paren(_)) =>
                {
                    let found = value.mac.tokens.to_string();
                    if found != *tokens {
                        return Err(format!(
                        "{at}: the body of '{name}!' must be exactly the approved token stream, found '{found}'"
                    ));
                    }
                    Ok(())
                }
                _ => Err(mismatch(at, &format!("the macro '{name}!(..)'"), expr)),
            },
            Shape::And(left, right) | Shape::Eq(left, right) => match expr {
                Expr::Binary(value) => {
                    let approved = matches!(
                        (&value.op, shape),
                        (BinOp::And(_), Shape::And(..)) | (BinOp::Eq(_), Shape::Eq(..))
                    );
                    if !approved {
                        return Err(mismatch(at, "a binary operator of the approved kind", expr));
                    }
                    expect(&format!("{at}: left operand"), &value.left, left)?;
                    expect(&format!("{at}: right operand"), &value.right, right)
                }
                _ => Err(mismatch(at, "a binary expression", expr)),
            },
            Shape::Return(base) => match expr {
                Expr::Return(value) => match &value.expr {
                    Some(returned) => expect(&format!("{at}: returned expression"), returned, base),
                    None => Err(mismatch(at, "a return with a value", expr)),
                },
                _ => Err(mismatch(at, "a return", expr)),
            },
        }
    }

    fn expect_args(
        at: &str,
        found: &syn::punctuated::Punctuated<Expr, syn::Token![,]>,
        args: &[Shape],
    ) -> Checked {
        let names: Vec<String> = found.iter().map(describe).collect();
        if found.len() != args.len() {
            return Err(format!(
                "{at}: approved {} argument(s), found {} ({})",
                args.len(),
                found.len(),
                names.join(", ")
            ));
        }
        for (index, (expr, shape)) in found.iter().zip(args).enumerate() {
            expect(&format!("{at}: argument {}", index + 1), expr, shape)?;
        }
        Ok(())
    }

    fn expect_fields(
        at: &str,
        found: &syn::punctuated::Punctuated<FieldValue, syn::Token![,]>,
        fields: &[StructField],
    ) -> Checked {
        if found.len() != fields.len() {
            return Err(format!(
                "{at}: approved {} struct field(s), found {}",
                fields.len(),
                found.len()
            ));
        }
        for (value, field) in found.iter().zip(fields) {
            let at = format!("{at}: field {:?}", field.name);
            match &value.member {
                Member::Named(member) if member == field.name => {}
                _ => {
                    return Err(format!(
                        "{at}: approved fields ordered {:?}, found {:?}",
                        fields.iter().map(|f| f.name).collect::<Vec<_>>(),
                        found
                            .iter()
                            .map(|f| render_member(&f.member))
                            .collect::<Vec<_>>()
                    ))
                }
            }
            expect_attrs(&at, &value.attrs, field.test_only)?;
            expect(&at, &value.expr, &field.value)?;
        }
        Ok(())
    }

    fn check_steps(at: &str, block: &syn::Block, steps: &[Step]) -> Checked {
        if block.stmts.len() != steps.len() {
            // Name the first statement that is not where the approved list puts it, so a
            // rejected mutation reads as the actual new site rather than as a shifted tail.
            for (index, (stmt, step)) in block.stmts.iter().zip(steps).enumerate() {
                if let Err(error) =
                    check_step(&format!("{at}: statement {}", index + 1), stmt, step)
                {
                    return Err(format!(
                        "{at}: approved {} statement(s), found {}; first divergence: {error}",
                        steps.len(),
                        block.stmts.len()
                    ));
                }
            }
            let extra: Vec<String> = block
                .stmts
                .iter()
                .enumerate()
                .skip(steps.len())
                .map(|(index, stmt)| format!("#{} {}", index + 1, describe_statement(stmt)))
                .collect();
            return Err(format!(
                "{at}: approved {} statement(s), found {}; unapproved: {}",
                steps.len(),
                block.stmts.len(),
                if extra.is_empty() {
                    "a statement of the approved list is missing".to_owned()
                } else {
                    extra.join("; ")
                }
            ));
        }
        for (index, (stmt, step)) in block.stmts.iter().zip(steps).enumerate() {
            check_step(&format!("{at}: statement {}", index + 1), stmt, step)?;
        }
        Ok(())
    }

    fn check_step(at: &str, stmt: &Stmt, step: &Step) -> Checked {
        match step {
            Step::Let {
                name,
                mutable,
                value,
            } => {
                let Stmt::Local(local) = stmt else {
                    return Err(format!(
                        "{at}: approved 'let {name} = ..', found {}",
                        describe_statement(stmt)
                    ));
                };
                expect_attrs(at, &local.attrs, false)?;
                let Pat::Ident(pat) = &local.pat else {
                    return Err(format!(
                        "{at}: approved 'let {name} = ..', found {}",
                        describe_statement(stmt)
                    ));
                };
                if pat.by_ref.is_some() || pat.subpat.is_some() || pat.ident != *name {
                    return Err(format!(
                        "{at}: approved 'let {name} = ..', found {}",
                        describe_statement(stmt)
                    ));
                }
                if pat.mutability.is_some() != *mutable {
                    return Err(format!(
                        "{at}: approved 'let {}{name} = ..', found {}",
                        if *mutable { "mut " } else { "" },
                        describe_statement(stmt)
                    ));
                }
                let Some(init) = &local.init else {
                    return Err(format!("{at}: the binding '{name}' has no initializer"));
                };
                if init.diverge.is_some() {
                    return Err(format!(
                        "{at}: the binding '{name}' has an unapproved else block"
                    ));
                }
                expect(&format!("{at}: initializer"), &init.expr, value)
            }
            Step::Assign { target, value } => {
                let Some(expr) = statement_expr(stmt) else {
                    return Err(format!(
                        "{at}: approved an assignment, found {}",
                        describe_statement(stmt)
                    ));
                };
                let Expr::Assign(assignment) = bare(expr) else {
                    return Err(format!(
                        "{at}: approved an assignment, found {}",
                        describe_statement(stmt)
                    ));
                };
                expect_attrs(at, expr_attrs(expr), false)?;
                expect(
                    &format!("{at}: assignment target"),
                    &assignment.left,
                    target,
                )?;
                expect(&format!("{at}: assigned value"), &assignment.right, value)
            }
            Step::Expr(shape) => {
                let Some(expr) = statement_expr(stmt) else {
                    return Err(format!(
                        "{at}: approved an expression statement, found {}",
                        describe_statement(stmt)
                    ));
                };
                expect_attrs(at, expr_attrs(expr), false)?;
                expect(at, expr, shape)
            }
            Step::TestOnlyExpr(shape) => {
                let Some(expr) = statement_expr(stmt) else {
                    return Err(format!(
                        "{at}: approved an expression statement, found {}",
                        describe_statement(stmt)
                    ));
                };
                expect_attrs(at, expr_attrs(expr), true)?;
                expect(at, expr, shape)
            }
            Step::Tail(shape) => {
                let Stmt::Expr(expr, None) = stmt else {
                    return Err(format!(
                        "{at}: approved a tail expression, found {}",
                        describe_statement(stmt)
                    ));
                };
                expect_attrs(at, expr_attrs(expr), false)?;
                expect(at, expr, shape)
            }
            Step::If { condition, then } => {
                let Some(expr) = statement_expr(stmt) else {
                    return Err(format!(
                        "{at}: approved an if, found {}",
                        describe_statement(stmt)
                    ));
                };
                let Expr::If(value) = bare(expr) else {
                    return Err(format!(
                        "{at}: approved an if, found {}",
                        describe_statement(stmt)
                    ));
                };
                expect_attrs(at, &value.attrs, false)?;
                if value.else_branch.is_some() {
                    return Err(format!("{at}: an approved if has no else branch"));
                }
                expect(&format!("{at}: condition"), &value.cond, condition)?;
                check_steps(&format!("{at}: then"), &value.then_branch, then)
            }
            Step::IfLet {
                pattern,
                test_only,
                scrutinee,
                then,
            } => {
                let Some(expr) = statement_expr(stmt) else {
                    return Err(format!(
                        "{at}: approved an if let, found {}",
                        describe_statement(stmt)
                    ));
                };
                let Expr::If(value) = bare(expr) else {
                    return Err(format!(
                        "{at}: approved an if let, found {}",
                        describe_statement(stmt)
                    ));
                };
                expect_attrs(at, &value.attrs, *test_only)?;
                if value.else_branch.is_some() {
                    return Err(format!("{at}: an approved if let has no else branch"));
                }
                let Expr::Let(binding) = bare(&value.cond) else {
                    return Err(format!("{at}: approved an if let condition"));
                };
                let found = render_pat(&binding.pat);
                if found != *pattern {
                    return Err(format!(
                        "{at}: approved pattern {pattern:?}, found {found:?}"
                    ));
                }
                expect(&format!("{at}: scrutinee"), &binding.expr, scrutinee)?;
                check_steps(&format!("{at}: then"), &value.then_branch, then)
            }
            Step::Use(want) => {
                let Stmt::Item(Item::Use(value)) = stmt else {
                    return Err(format!(
                        "{at}: approved 'use {want};', found {}",
                        describe_statement(stmt)
                    ));
                };
                if !code_attrs(&value.attrs).is_empty() {
                    return Err(format!("{at}: unapproved attribute on the use declaration"));
                }
                let found = render_use_tree(&value.tree);
                if value.leading_colon.is_some() || found != *want {
                    return Err(format!(
                        "{at}: approved 'use {want};', found 'use {found};'"
                    ));
                }
                Ok(())
            }
        }
    }

    fn statement_expr(stmt: &Stmt) -> Option<&Expr> {
        match stmt {
            Stmt::Expr(expr, _) => Some(expr),
            _ => None,
        }
    }

    fn is_doc(attr: &Attribute) -> bool {
        attr.path().is_ident("doc")
    }

    /// Attributes that can affect compilation. Documentation comments are not code.
    fn code_attrs(attrs: &[Attribute]) -> Vec<&Attribute> {
        attrs.iter().filter(|attr| !is_doc(attr)).collect()
    }

    fn expect_attrs(at: &str, attrs: &[Attribute], test_only: bool) -> Checked {
        let attrs = code_attrs(attrs);
        if test_only {
            if attrs.len() == 1 && is_cfg_test(attrs[0]) {
                return Ok(());
            }
            return Err(format!("{at}: approved exactly one #[cfg(test)] attribute"));
        }
        if attrs.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "{at}: unapproved attribute on an always-compiled statement"
            ))
        }
    }

    fn is_cfg_test(attr: &Attribute) -> bool {
        attr.path().is_ident("cfg")
            && attr
                .meta
                .require_list()
                .map(|list| list.tokens.to_string().trim() == "test")
                .unwrap_or(false)
    }

    fn expr_attrs(expr: &Expr) -> &[Attribute] {
        match expr {
            Expr::Assign(value) => &value.attrs,
            Expr::Await(value) => &value.attrs,
            Expr::Binary(value) => &value.attrs,
            Expr::Block(value) => &value.attrs,
            Expr::Call(value) => &value.attrs,
            Expr::Closure(value) => &value.attrs,
            Expr::Field(value) => &value.attrs,
            Expr::If(value) => &value.attrs,
            Expr::Index(value) => &value.attrs,
            Expr::Lit(value) => &value.attrs,
            Expr::Macro(value) => &value.attrs,
            Expr::Match(value) => &value.attrs,
            Expr::MethodCall(value) => &value.attrs,
            Expr::Paren(value) => &value.attrs,
            Expr::Path(value) => &value.attrs,
            Expr::Reference(value) => &value.attrs,
            Expr::Return(value) => &value.attrs,
            Expr::Struct(value) => &value.attrs,
            Expr::Try(value) => &value.attrs,
            Expr::Unary(value) => &value.attrs,
            _ => &[],
        }
    }

    trait Guarded {
        fn signature(&self) -> &syn::Signature;
        fn attributes(&self) -> &[Attribute];
        fn body(&self) -> &syn::Block;
    }

    impl Guarded for ItemFn {
        fn signature(&self) -> &syn::Signature {
            &self.sig
        }

        fn attributes(&self) -> &[Attribute] {
            &self.attrs
        }

        fn body(&self) -> &syn::Block {
            &self.block
        }
    }

    impl Guarded for syn::ImplItemFn {
        fn signature(&self) -> &syn::Signature {
            &self.sig
        }

        fn attributes(&self) -> &[Attribute] {
            &self.attrs
        }

        fn body(&self) -> &syn::Block {
            &self.block
        }
    }

    fn check_fn<F: Guarded>(
        ctx: &str,
        function: &F,
        is_async: bool,
        test_only: bool,
        args: &[&str],
        ret: &str,
        steps: &[Step],
    ) -> Checked {
        check_signature(ctx, function.signature(), is_async, args, ret)?;
        if test_only {
            let attrs = code_attrs(function.attributes());
            if attrs.len() != 1 || !is_cfg_test(attrs[0]) {
                return Err(format!(
                    "{ctx}: approved exactly one #[cfg(test)] attribute"
                ));
            }
        } else if !code_attrs(function.attributes()).is_empty() {
            return Err(format!("{ctx}: unapproved attribute on the function"));
        }
        check_steps(ctx, function.body(), steps)
    }

    fn check_signature(
        ctx: &str,
        sig: &syn::Signature,
        is_async: bool,
        args: &[&str],
        ret: &str,
    ) -> Checked {
        if sig.asyncness.is_some() != is_async {
            return Err(format!(
                "{ctx}: the async keyword differs from the approved signature"
            ));
        }
        if sig.constness.is_some()
            || sig.unsafety.is_some()
            || sig.abi.is_some()
            || sig.variadic.is_some()
            || !sig.generics.params.is_empty()
            || sig.generics.where_clause.is_some()
        {
            return Err(format!(
                "{ctx}: unapproved signature modifier or generic parameter"
            ));
        }
        let found: Vec<String> = sig.inputs.iter().map(render_arg).collect();
        let want: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        if found != want {
            return Err(format!(
                "{ctx}: approved parameters {want:?}, found {found:?}"
            ));
        }
        let found = match &sig.output {
            ReturnType::Default => String::new(),
            ReturnType::Type(_, ty) => render_type(ty),
        };
        if found != ret {
            return Err(format!(
                "{ctx}: approved return type {ret:?}, found {found:?}"
            ));
        }
        Ok(())
    }

    fn parse(name: &str, source: &str) -> syn::File {
        syn::parse_file(source)
            .unwrap_or_else(|error| panic!("{name}: the settlement source does not parse: {error}"))
    }

    fn top_fn<'a>(file: &'a syn::File, name: &str) -> Result<&'a ItemFn, String> {
        let found: Vec<&ItemFn> = file
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Fn(function) if function.sig.ident == name => Some(function),
                _ => None,
            })
            .collect();
        match found.as_slice() {
            [one] => Ok(one),
            [] => Err(format!("settlement source: no unique 'fn {name}' to guard")),
            many => Err(format!(
                "settlement source: 'fn {name}' is ambiguous ({} definitions)",
                many.len()
            )),
        }
    }

    fn impl_method<'a>(
        file: &'a syn::File,
        self_name: &str,
        trait_name: Option<&str>,
        method: &str,
    ) -> Result<&'a syn::ImplItemFn, String> {
        let mut found = Vec::new();
        for item in &file.items {
            let Item::Impl(block) = item else { continue };
            if type_head(&block.self_ty).as_deref() != Some(self_name) {
                continue;
            }
            let trait_matches = match (&block.trait_, trait_name) {
                (None, None) => true,
                (Some((_, path, _)), Some(want)) => path
                    .segments
                    .last()
                    .is_some_and(|segment| segment.ident == want),
                _ => false,
            };
            if !trait_matches {
                continue;
            }
            for entry in &block.items {
                if let ImplItem::Fn(function) = entry {
                    if function.sig.ident == method {
                        found.push(function);
                    }
                }
            }
        }
        match found.as_slice() {
            [one] => Ok(one),
            [] => Err(format!(
                "settlement source: no unique 'impl {self_name} {method}' to guard"
            )),
            many => Err(format!(
                "settlement source: '{self_name}::{method}' is ambiguous ({} definitions)",
                many.len()
            )),
        }
    }

    fn type_head(ty: &Type) -> Option<String> {
        match ty {
            Type::Path(path) => path.path.segments.last().map(|s| s.ident.to_string()),
            Type::Reference(reference) => type_head(&reference.elem),
            _ => None,
        }
    }

    fn render_arg(arg: &FnArg) -> String {
        match arg {
            FnArg::Receiver(receiver) => {
                let mut out = String::new();
                if receiver.reference.is_some() {
                    out.push('&');
                }
                if receiver.mutability.is_some() {
                    out.push_str("mut ");
                }
                out.push_str("self");
                out
            }
            FnArg::Typed(typed) => {
                format!("{}: {}", render_pat(&typed.pat), render_type(&typed.ty))
            }
        }
    }

    fn render_type(ty: &Type) -> String {
        match ty {
            Type::Path(path) => render_path(&path.path),
            Type::Reference(reference) => {
                let lifetime = reference
                    .lifetime
                    .as_ref()
                    .map(|life| format!("'{} ", life.ident))
                    .unwrap_or_default();
                let mutable = if reference.mutability.is_some() {
                    "mut "
                } else {
                    ""
                };
                format!("&{lifetime}{mutable}{}", render_type(&reference.elem))
            }
            Type::TraitObject(object) => format!(
                "dyn {}",
                object
                    .bounds
                    .iter()
                    .map(render_bound)
                    .collect::<Vec<_>>()
                    .join(" + ")
            ),
            Type::Slice(slice) => format!("[{}]", render_type(&slice.elem)),
            Type::Tuple(tuple) => format!(
                "({})",
                tuple
                    .elems
                    .iter()
                    .map(render_type)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            _ => "an unapproved type".to_owned(),
        }
    }

    fn render_bound(bound: &TypeParamBound) -> String {
        match bound {
            TypeParamBound::Trait(trait_bound) => render_path(&trait_bound.path),
            _ => "an unapproved bound".to_owned(),
        }
    }

    fn render_path(path: &syn::Path) -> String {
        let mut out = String::new();
        if path.leading_colon.is_some() {
            out.push_str("::");
        }
        let segments: Vec<String> = path
            .segments
            .iter()
            .map(|segment| {
                let mut text = segment.ident.to_string();
                match &segment.arguments {
                    PathArguments::None => {}
                    PathArguments::AngleBracketed(args) => {
                        let inner: Vec<String> = args
                            .args
                            .iter()
                            .map(|arg| match arg {
                                GenericArgument::Type(ty) => render_type(ty),
                                GenericArgument::Lifetime(life) => format!("'{}", life.ident),
                                _ => "an unapproved generic argument".to_owned(),
                            })
                            .collect();
                        text.push('<');
                        text.push_str(&inner.join(", "));
                        text.push('>');
                    }
                    PathArguments::Parenthesized(_) => text.push_str("(..)"),
                }
                text
            })
            .collect();
        out.push_str(&segments.join("::"));
        out
    }

    fn render_member(member: &Member) -> String {
        match member {
            Member::Named(ident) => ident.to_string(),
            Member::Unnamed(index) => index.index.to_string(),
        }
    }

    fn render_pat(pat: &Pat) -> String {
        match pat {
            Pat::Ident(ident) => {
                let mut out = String::new();
                if ident.by_ref.is_some() {
                    out.push_str("ref ");
                }
                if ident.mutability.is_some() {
                    out.push_str("mut ");
                }
                out.push_str(&ident.ident.to_string());
                if let Some((_, sub)) = &ident.subpat {
                    out.push_str(" @ ");
                    out.push_str(&render_pat(sub));
                }
                out
            }
            Pat::Wild(_) => "_".to_owned(),
            Pat::Path(path) => render_path(&path.path),
            Pat::TupleStruct(tuple) => format!(
                "{}({})",
                render_path(&tuple.path),
                tuple
                    .elems
                    .iter()
                    .map(render_pat)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Pat::Tuple(tuple) => format!(
                "({})",
                tuple
                    .elems
                    .iter()
                    .map(render_pat)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Pat::Or(or) => or
                .cases
                .iter()
                .map(render_pat)
                .collect::<Vec<_>>()
                .join(" | "),
            Pat::Reference(reference) => format!("&{}", render_pat(&reference.pat)),
            Pat::Lit(lit) => match &lit.lit {
                Lit::Str(value) => format!("{:?}", value.value()),
                _ => "a literal".to_owned(),
            },
            _ => "an unapproved pattern".to_owned(),
        }
    }

    fn render_use_tree(tree: &UseTree) -> String {
        match tree {
            UseTree::Path(path) => format!("{}::{}", path.ident, render_use_tree(&path.tree)),
            UseTree::Name(name) => name.ident.to_string(),
            UseTree::Rename(rename) => format!("{} as {}", rename.ident, rename.rename),
            UseTree::Glob(_) => "*".to_owned(),
            UseTree::Group(group) => format!(
                "{{{}}}",
                group
                    .items
                    .iter()
                    .map(render_use_tree)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }

    fn describe_statement(stmt: &Stmt) -> String {
        match stmt {
            Stmt::Local(local) => match &local.init {
                Some(init) => format!(
                    "'let {} = {}'",
                    render_pat(&local.pat),
                    describe(&init.expr)
                ),
                None => format!("'let {}'", render_pat(&local.pat)),
            },
            Stmt::Expr(expr, None) => format!("tail '{}'", describe(expr)),
            Stmt::Expr(expr, Some(_)) => format!("'{};'", describe(expr)),
            Stmt::Item(_) => "an item".to_owned(),
            Stmt::Macro(stmt) => {
                format!("the macro statement '{}!(..)'", render_path(&stmt.mac.path))
            }
        }
    }

    fn describe(expr: &Expr) -> String {
        match bare(expr) {
            Expr::Path(path) => format!("the path '{}'", render_path(&path.path)),
            Expr::Lit(lit) => match &lit.lit {
                Lit::Str(value) => format!("the string {:?}", value.value()),
                _ => "a literal".to_owned(),
            },
            Expr::Field(value) => format!(
                "the field '{}' of {}",
                render_member(&value.member),
                describe(&value.base)
            ),
            Expr::Call(value) => format!(
                "a call to {} with {} argument(s)",
                describe(&value.func),
                value.args.len()
            ),
            Expr::MethodCall(value) => format!(
                "the method call '.{}(..)' on {}",
                value.method,
                describe(&value.receiver)
            ),
            Expr::Macro(value) => format!("the macro '{}!(..)'", render_path(&value.mac.path)),
            Expr::Await(value) => format!("the await of {}", describe(&value.base)),
            Expr::Reference(value) => format!("a reference to {}", describe(&value.expr)),
            Expr::Unary(value) => format!("the negation of {}", describe(&value.expr)),
            Expr::Closure(value) => format!("a closure with {} parameter(s)", value.inputs.len()),
            Expr::Block(_) => "a block".to_owned(),
            Expr::Match(_) => "a match".to_owned(),
            Expr::Struct(value) => format!("the struct literal '{}'", render_path(&value.path)),
            Expr::Index(value) => format!("an index of {}", describe(&value.expr)),
            Expr::Assign(_) => "an assignment".to_owned(),
            Expr::Return(_) => "a return".to_owned(),
            Expr::If(_) => "an if".to_owned(),
            Expr::Binary(_) => "a binary expression".to_owned(),
            _ => "an unapproved expression".to_owned(),
        }
    }

    fn mismatch(at: &str, want: &str, found: &Expr) -> String {
        format!("{at}: expected {want}, found {}", describe(found))
    }

    /// The mandatory regression: the compiled settlement source is exactly the approved
    /// evidence path, so a lookup that finds nothing still fails here even when the
    /// runtime receipts are unchanged.
    #[test]
    fn settlement_source_is_a_closed_syntax_allowlist() {
        require_approved(
            include_str!("native_command_budget.rs"),
            include_str!("native_effects.rs"),
        )
        .unwrap_or_else(|error| panic!("settlement source is outside the approved shape: {error}"));
    }
}
