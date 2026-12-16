//! Admission for runtime-owned launches. A permit is not an OS memory limit.
use cortex_core::{
    channels, lifecycle, ownership, store::executor::StoreExecutor, CoreError, CoreResult,
};
use serde_json::{json, Value};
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

mod cpu;

const CPU_BUSY: &str = "cpu_busy";

const CGROUP_ROOT: &str = "/sys/fs/cgroup";
const MAX_SLOTS: u8 = 8;
/// Ceiling of the automatic heavy command slot count; the slots actually offered follow the
/// host's available memory, cores and pressure at each admission.
const DEFAULT_AUTO_MAX: u8 = 6;
/// What one build or test suite is assumed to need beyond the heavy floor, and the cores it
/// is assumed to use. Both are budgets for admission, not limits on the command.
const COMMAND_SLOT_KIB: u64 = 2 * 1024 * 1024;
const COMMAND_SLOT_CPUS: usize = 2;

/// Environment variable that replaces the host's memory, stall and CPU measurements read by
/// every admission gate with one fixed, quiet reading ([`FIXED_MEASUREMENTS`]). Test processes
/// set it (`tests/support/hermetic.rs`) so that what a fixture launches never waits on, or is
/// refused by, how busy the machine running the suite happens to be: the gates themselves are
/// tested with explicit samples. Only a debug build honours it; a release build always
/// measures the host, whatever its environment says.
pub const MEASUREMENTS_ENV: &str = "CORTEX_RESOURCE_MEASUREMENTS";
/// The value of [`MEASUREMENTS_ENV`] that selects the fixed reading.
pub const FIXED_MEASUREMENTS: &str = "fixed-quiet";
/// Available memory of the fixed reading (64 GiB): above every floor and the ample mark.
const FIXED_AVAILABLE_KIB: u64 = 64 * 1024 * 1024;

fn cpu_utilization() -> Option<f64> {
    if fixed_measurements() {
        Some(0.0)
    } else {
        cpu::utilization()
    }
}

pub(super) fn start_cpu_sampling() -> impl Drop {
    struct Sampler(tokio::task::JoinHandle<()>);
    impl Drop for Sampler {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    cpu_utilization();
    Sampler(tokio::spawn(async {
        loop {
            tokio::time::sleep(SAMPLE_CYCLE).await;
            cpu_utilization();
        }
    }))
}

fn fixed_measurements() -> bool {
    cfg!(debug_assertions)
        && std::env::var_os(MEASUREMENTS_ENV).is_some_and(|value| value == FIXED_MEASUREMENTS)
}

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
                memory.include_launch_margin(maximum, current.saturating_sub(inactive_file));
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
    launch_margin_kib: Option<u64>,
}

fn meminfo_kib(meminfo: &str, key: &str) -> Option<u64> {
    let mut fields = meminfo
        .lines()
        .find_map(|line| line.strip_prefix(key))?
        .split_whitespace();
    let value = fields.next()?.parse().ok()?;
    (fields.next()? == "kB").then_some(value)
}

impl Memory {
    // Measure the remaining room up to the 80% launch threshold separately
    // at each boundary, before combining the ordinary headroom estimates.
    fn include_launch_margin(&mut self, total: u64, used: u64) {
        let threshold = (u128::from(total) * 4 / 5) as u64;
        let margin = threshold.saturating_sub(used) / 1024;
        self.launch_margin_kib = Some(
            self.launch_margin_kib
                .map_or(margin, |prior| prior.min(margin)),
        );
    }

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
        Self {
            available_kib: meminfo_kib(meminfo, "MemAvailable:"),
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
    cpu_utilization: Option<f64>,
}

impl Host {
    fn read() -> Self {
        if fixed_measurements() {
            return Self {
                memory: Memory {
                    available_kib: Some(FIXED_AVAILABLE_KIB),
                    full_avg10: Some(0.0),
                    some_avg10: Some(0.0),
                    ..Memory::default()
                },
                cpus: std::thread::available_parallelism().map_or(1, usize::from),
                cpu_pressure: Some(0.0),
                cpu_utilization: Some(0.0),
            };
        }
        let meminfo = fs::read_to_string("/proc/meminfo").unwrap_or_default();
        let mut memory = Memory::parse(
            &meminfo,
            &fs::read_to_string("/proc/pressure/memory").unwrap_or_default(),
        );
        if let Some((total, available)) = meminfo_kib(&meminfo, "MemTotal:")
            .filter(|&total| total > 0)
            .zip(memory.available_kib)
        {
            memory.include_launch_margin(
                total.saturating_mul(1024),
                total.saturating_sub(available).saturating_mul(1024),
            );
        }
        let cgroup = fs::read_to_string("/proc/self/cgroup")
            .ok()
            .and_then(|stat| cgroup_memory(&stat, Path::new(CGROUP_ROOT)));
        if let Some(group) = cgroup {
            memory.launch_margin_kib = memory
                .launch_margin_kib
                .into_iter()
                .chain(group.launch_margin_kib)
                .min();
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
            cpu_utilization: cpu_utilization(),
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
        Self::sample_with_cache(true)
    }

    fn sample_engine() -> Self {
        Self::sample_with_cache(false)
    }

    fn sample_with_cache(reuse: bool) -> Self {
        static ADMISSION: Mutex<PressureAdmission> = Mutex::new(PressureAdmission::new());
        let mut admission = ADMISSION.lock().unwrap_or_else(|e| e.into_inner());
        if !reuse {
            admission.cached = None;
        }
        let mut host = admission.sample(Instant::now(), Limits::host(), Self::read);
        host.cpu_utilization = cpu_utilization();
        host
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

impl Host {
    /// Heavy command slots from what this host has now: available memory above the heavy
    /// floor in [`COMMAND_SLOT_KIB`] units, cores in [`COMMAND_SLOT_CPUS`] units, never above
    /// `ceiling`. A missing measurement leaves one slot. Sustained memory stalls collapse the
    /// budget to one slot, except that stalls below 5% do not while 20 GiB is available
    /// (the same relaxation as the launch gates). CPU pressure scales the budget down in
    /// steps instead of dropping it to one: it halves from 25% and falls to one at 60%.
    fn command_slots(self, reserve_kib: u64, ceiling: u8) -> u8 {
        let (Some(available), Some(cpu), Some(stall)) = (
            self.memory.available_kib,
            self.cpu_pressure,
            self.memory.full_avg10,
        ) else {
            return 1;
        };
        let ample = available >= AMPLE_KIB;
        if stall >= if ample { 5.0 } else { 1.0 } {
            return 1;
        }
        let ceiling = usize::from(ceiling).max(1);
        let by_memory = (available.saturating_sub(reserve_kib) / COMMAND_SLOT_KIB) as usize;
        let by_cpu = self.cpus / COMMAND_SLOT_CPUS;
        let budget = by_memory.min(by_cpu).clamp(1, ceiling);
        let scaled = if cpu >= 60.0 {
            1
        } else if cpu >= 25.0 {
            budget.div_ceil(2)
        } else {
            budget
        };
        scaled.max(1) as u8
    }
}

/// A measurement that was available during pressure must still be observable
/// before a quiet interval counts. Hosts without PSI can recover on headroom.
#[derive(Clone, Copy, Default)]
struct RecoveryMetrics {
    headroom: bool,
    full: bool,
    some: bool,
}

impl RecoveryMetrics {
    fn observe(&mut self, headroom: bool, [full, some]: [Option<f64>; 2]) {
        self.headroom |= headroom;
        self.full |= full.is_some();
        self.some |= some.is_some();
    }

    fn present(self, headroom: bool, [full, some]: [Option<f64>; 2]) -> bool {
        (!self.headroom || headroom)
            && (!self.full || full.is_some())
            && (!self.some || some.is_some())
    }
}

/// Shared by all launch paths and project stores in this service. PSI's avg10
/// already reports sustained stalls; latch on entry, require a quiet sample
/// before reopening. Concurrent waiters reuse the same sample.
struct PressureAdmission {
    cached: Option<(Instant, Host)>,
    held: Option<RecoveryMetrics>,
}

impl PressureAdmission {
    const fn new() -> Self {
        Self {
            cached: None,
            held: None,
        }
    }

    fn sample(&mut self, now: Instant, limits: Limits, read: impl FnOnce() -> Host) -> Host {
        if let Some((at, host)) = self.cached {
            if now.duration_since(at) < SAMPLE_CYCLE {
                return host;
            }
        }
        let mut host = read();
        let m = host.memory;
        // Stalls with plenty of memory available come from swap-in of idle programs, not from a
        // shortage new work would deepen: hold for stalls only when available memory is short.
        let ample = m
            .available_kib
            .is_some_and(|kib| kib >= limits.heavy_kib.saturating_mul(4).max(AMPLE_KIB));
        if (!ample
            && (m.full_avg10.is_some_and(|p| p >= 5.0) || m.some_avg10.is_some_and(|p| p >= 20.0)))
            || m.full_avg10.is_some_and(|p| p >= 25.0)
            || m.available_kib.is_some_and(|kib| kib < limits.heavy_kib)
        {
            self.held
                .get_or_insert_default()
                .observe(m.available_kib.is_some(), [m.full_avg10, m.some_avg10]);
        } else if let Some(required) = self.held {
            let quiet = required.present(m.available_kib.is_some(), [m.full_avg10, m.some_avg10])
                && (ample
                    || m.full_avg10.is_none_or(|p| p < 1.0)
                        && m.some_avg10.is_none_or(|p| p < 5.0))
                && m.full_avg10.is_none_or(|p| p < 25.0)
                && m.available_kib.is_none_or(|kib| kib >= limits.heavy_kib);
            if quiet {
                self.held = None;
            }
        }
        host.memory.pressure_hold = self.held.is_some();
        self.cached = Some((now, host));
        host
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Work {
    Engine,
    /// Known low-footprint direct executables and read-only Git queries.
    Light,
    /// Interpreter scripts, shell wrappers and other programs that are not known to be a
    /// build or a test suite. They keep the heavy memory floor but never take a heavy slot.
    Standard,
    /// Compilers, package-manager scripts, build tools and test runners.
    Heavy,
}

/// Programs that never need more than a few megabytes and finish in moments.
const LIGHT_PROGRAMS: &[&str] = &[
    "rg",
    "grep",
    "egrep",
    "fgrep",
    "cat",
    "ls",
    "pwd",
    "printf",
    "echo",
    "true",
    "false",
    "test",
    "[",
    "stat",
    "wc",
    "head",
    "tail",
    "sort",
    "uniq",
    "cut",
    "tr",
    "diff",
    "cmp",
    "sha256sum",
    "sha1sum",
    "sha512sum",
    "md5sum",
    "b3sum",
    "basename",
    "dirname",
    "realpath",
    "readlink",
    "which",
    "whoami",
    "date",
    "uname",
    "id",
    "env",
    "file",
    "jq",
    "find",
    "sed",
    "awk",
    "xxd",
    "od",
    "less",
    "tree",
    "du",
    "df",
    "ps",
    "nproc",
    "free",
];

/// Compilers, build systems and test runners: the work that really needs memory and cores.
const HEAVY_PROGRAMS: &[&str] = &[
    "cargo",
    "rustc",
    "rustdoc",
    "clippy-driver",
    "cc",
    "gcc",
    "g++",
    "c++",
    "clang",
    "clang++",
    "ld",
    "make",
    "gmake",
    "cmake",
    "ninja",
    "meson",
    "bazel",
    "gradle",
    "gradlew",
    "mvn",
    "ant",
    "go",
    "tsc",
    "vite",
    "webpack",
    "rollup",
    "esbuild",
    "turbo",
    "nx",
    "next",
    "jest",
    "vitest",
    "mocha",
    "playwright",
    "cypress",
    "pytest",
    "tox",
    "nox",
    "dotnet",
    "swift",
    "swiftc",
    "flutter",
    "dart",
    "docker",
    "podman",
    "buildah",
    "blender",
    "slint-compiler",
    "tauri",
    "wasm-pack",
    "trunk",
    "xcodebuild",
    "msbuild",
    "npm",
    "pnpm",
    "yarn",
    "npx",
    "bun",
    "bunx",
    "deno",
    "pip",
    "pip3",
    "uv",
    "poetry",
    "gem",
    "bundle",
    "composer",
    "apt",
    "apt-get",
    "dpkg",
];

/// Git subcommands that only read the repository.
const GIT_READ_ONLY: &[&str] = &[
    "status",
    "diff",
    "log",
    "show",
    "rev-parse",
    "ls-files",
    "ls-tree",
    "cat-file",
    "rev-list",
    "describe",
    "blame",
    "grep",
    "merge-base",
    "check-ignore",
    "diff-tree",
    "diff-files",
    "diff-index",
    "show-ref",
    "name-rev",
    "symbolic-ref",
    "var",
    "shortlog",
    "whatchanged",
    "for-each-ref",
    "count-objects",
    "check-attr",
    "version",
];

/// npm-family subcommands that only print information.
const PACKAGE_READ_ONLY: &[&str] = &[
    "--version",
    "-v",
    "version",
    "help",
    "ls",
    "list",
    "config",
    "view",
    "info",
    "root",
    "prefix",
    "bin",
    "whoami",
    "ping",
    "outdated",
    "audit",
    "pack",
    "explain",
    "why",
    "docs",
    "search",
];

fn program_name(token: &str) -> &str {
    Path::new(token)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(token)
}

/// Strips wrappers that only prepare an environment or a limit for the real program.
fn unwrap_command(argv: &[String]) -> &[String] {
    let mut rest = argv;
    for _ in 0..4 {
        let Some(first) = rest.first() else { break };
        let skip = match program_name(first) {
            "env" => rest[1..]
                .iter()
                .position(|a| !(a.starts_with('-') || a.contains('=')))
                .map(|i| i + 1),
            "time" | "command" | "exec" | "nohup" | "ionice" | "nice" | "stdbuf" => rest[1..]
                .iter()
                .position(|a| !a.starts_with('-') && !a.chars().all(|c| c.is_ascii_digit()))
                .map(|i| i + 1),
            "timeout" => rest[1..]
                .iter()
                .position(|a| !a.starts_with('-') && !a.starts_with(|c: char| c.is_ascii_digit()))
                .map(|i| i + 1),
            _ => None,
        };
        match skip {
            Some(index) => rest = &rest[index..],
            None => break,
        }
    }
    rest
}

/// The Git subcommand after global options (`-C <dir>`, `-c <k=v>` take a value).
fn git_subcommand(args: &[String]) -> Option<&str> {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" => {
                args.next();
            }
            flag if flag.starts_with('-') => {}
            name => return Some(name),
        }
    }
    None
}

fn script_names_heavy_program(script: &str) -> bool {
    script
        .split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '+' | '.')))
        .any(|word| HEAVY_PROGRAMS.contains(&word))
}

impl Work {
    /// Only real builds, compilers and test suites are heavy. Known low-footprint programs
    /// are light and everything else is standard. An environment wrapper (`env`, `time`,
    /// `timeout`, `nice`) is classified by the program it runs; a shell or interpreter
    /// command string is heavy only when it names a heavy program. Arguments of other
    /// programs are not parsed.
    pub(super) fn command(argv: &[String]) -> Self {
        let argv = unwrap_command(argv);
        let Some(program) = argv.first().map(|p| program_name(p)) else {
            return Self::Standard;
        };
        let sub = || {
            argv[1..]
                .iter()
                .find(|a| !a.starts_with('-'))
                .map(String::as_str)
        };
        match program {
            "git" => match git_subcommand(&argv[1..]) {
                Some(name) if GIT_READ_ONLY.contains(&name) => Self::Light,
                Some(
                    "clone" | "gc" | "repack" | "fetch" | "pull" | "submodule" | "worktree" | "lfs",
                ) => Self::Heavy,
                _ => Self::Standard,
            },
            "npm" | "pnpm" | "yarn" | "npx" | "bun" | "bunx" | "deno" | "pip" | "pip3" | "uv"
            | "poetry" | "gem" | "bundle" | "composer" | "apt" | "apt-get" | "dpkg" => {
                match sub() {
                    Some(name) if PACKAGE_READ_ONLY.contains(&name) => Self::Light,
                    None if argv[1..]
                        .iter()
                        .any(|a| PACKAGE_READ_ONLY.contains(&a.as_str())) =>
                    {
                        Self::Light
                    }
                    _ => Self::Heavy,
                }
            }
            "bash" | "sh" | "zsh" | "dash" => {
                let script = argv[1..]
                    .iter()
                    .position(|a| a == "-c" || a == "-lc" || a == "-ic")
                    .and_then(|i| argv.get(i + 2));
                match script {
                    Some(script) if script_names_heavy_program(script) => Self::Heavy,
                    Some(_) => Self::Standard,
                    // A script file is unknown content.
                    None => Self::Standard,
                }
            }
            "python" | "python3" | "node" | "ruby" | "perl" | "php" => {
                if program.starts_with("python")
                    && argv.windows(2).any(|w| {
                        w[0] == "-m" && matches!(w[1].as_str(), "pytest" | "tox" | "nox" | "build")
                    })
                {
                    Self::Heavy
                } else {
                    Self::Standard
                }
            }
            name if LIGHT_PROGRAMS.contains(&name) => Self::Light,
            name if HEAVY_PROGRAMS.contains(&name) => Self::Heavy,
            _ => Self::Standard,
        }
    }
}

/// Available memory that counts as plenty whatever the stall figures say (20 GiB).
const AMPLE_KIB: u64 = 20 * 1024 * 1024;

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
        let ample = sample
            .available_kib
            .is_some_and(|kib| kib >= self.heavy_kib.saturating_mul(4).max(AMPLE_KIB));
        if sample
            .full_avg10
            .is_some_and(|avg| avg >= if ample { 25.0 } else { 10.0 })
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
            Work::Light => self.critical_kib,
            Work::Engine | Work::Standard | Work::Heavy => self.heavy_kib,
        };
        sample
            .available_kib
            .filter(|&available| available < floor)
            .map(|_| "memory_headroom")
    }

    fn heavy_slots(self, host: Host) -> u8 {
        self.slots
            .unwrap_or_else(|| host.command_slots(self.heavy_kib, self.auto_max))
    }

    fn launch_pressure(self, host: Host, work: Work, reserve: u64) -> Option<&'static str> {
        self.pressure(host.memory, work)
            .or_else(|| {
                host.memory
                    .launch_margin_kib
                    .filter(|&margin| margin <= reserve)
                    .map(|_| "memory_hard_limit")
            })
            .or_else(|| cpu_busy(host.cpu_utilization).map(|_| CPU_BUSY))
    }
}

/// Overrides how many engines of this host user may start at once (1 to 4).
pub const ENGINE_START_SLOTS_ENV: &str = "CORTEX_ENGINE_START_SLOTS";
fn engine_start_slots_for(configured: Option<&str>) -> Option<u8> {
    configured
        .and_then(|value| value.trim().parse().ok())
        .filter(|slots| (1..=4).contains(slots))
}

fn engine_start_slots() -> Option<u8> {
    #[cfg(test)]
    if let Ok(slots) = ENGINE_START_SLOTS_FIXTURE.try_with(|slots| *slots) {
        return Some(slots);
    }
    engine_start_slots_for(std::env::var(ENGINE_START_SLOTS_ENV).ok().as_deref())
}

/// Budget for concurrent members of one queue-driven sprint.
/// A missing pressure signal leaves a single admission slot. Active members
/// keep running when the budget contracts.
pub(super) fn sprint_task_limit() -> usize {
    sprint_limit(Limits::host(), Host::sample())
}

fn sprint_limit(limits: Limits, host: Host) -> usize {
    if limits
        .launch_pressure(host, Work::Engine, STARTUP_RESERVE_KIB)
        .is_some()
    {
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
    _engine_startup: Option<UnixDatagram>,
    launch: Option<Launch>,
}

fn bind_slot(namespace: &str, name: &str) -> CoreResult<Option<UnixDatagram>> {
    let address = SocketAddr::from_abstract_name(format!("{namespace}.{name}"))?;
    match UnixDatagram::bind_addr(&address) {
        Ok(socket) => Ok(Some(socket)),
        Err(error) if error.kind() == io::ErrorKind::AddrInUse => Ok(None),
        Err(error) => Err(error.into()),
    }
}

// The head short text holds this turn while it waits for headroom or a start
// slot. Ordinary starts take the same turn only long enough to claim a slot.
// Neither the turn nor a failed slot attempt holds up an ongoing handshake.
const ENGINE_ADMISSION_TURN: &str = "engine.turn";

fn try_engine_start(
    namespace: &str,
    _turn: &UnixDatagram,
    slots: u8,
) -> CoreResult<Option<UnixDatagram>> {
    for index in 0..slots {
        if let Some(slot) = bind_slot(namespace, &format!("engine.{index}"))? {
            return Ok(Some(slot));
        }
    }
    Ok(None)
}

fn engine_headroom(
    namespace: &str,
    slot: Option<UnixDatagram>,
    source: impl FnOnce() -> Host,
    limits: Limits,
) -> CoreResult<Result<Permit, &'static str>> {
    let (startup, reserved) = reserve_startup(namespace)?;
    if let Some(reason) = limits.launch_pressure(source(), Work::Engine, reserved) {
        return Ok(Err(reason));
    }
    Ok(Ok(Permit {
        _slot: slot,
        _engine_startup: Some(startup),
        launch: None,
    }))
}

fn try_admit(
    source: impl FnOnce() -> Host,
    limits: Limits,
    work: Work,
    namespace: &str,
) -> CoreResult<Result<Permit, &'static str>> {
    try_admit_mode(source, limits, work, namespace, false)
}

/// `exclusive` admits only while no other command holds a heavy slot (a rerun of a
/// failure that may have come from contention): the decision is made under the same
/// admission lock that counts the slots, after the same memory-pressure gate.
fn try_admit_mode(
    source: impl FnOnce() -> Host,
    limits: Limits,
    work: Work,
    namespace: &str,
    exclusive: bool,
) -> CoreResult<Result<Permit, &'static str>> {
    if work == Work::Engine {
        let slot = if let Some(slots) = engine_start_slots() {
            let Some(turn) = bind_slot(namespace, ENGINE_ADMISSION_TURN)? else {
                return Ok(Err("engine_start_slot"));
            };
            let Some(slot) = try_engine_start(namespace, &turn, slots)? else {
                return Ok(Err("engine_start_slot"));
            };
            Some(slot)
        } else {
            None
        };
        return engine_headroom(namespace, slot, source, limits);
    }
    let sample = source();
    if let Some(reason) = limits.launch_pressure(sample, work, STARTUP_RESERVE_KIB) {
        return Ok(Err(reason));
    }
    if work == Work::Heavy || exclusive {
        let Some(_decision) = bind_slot(namespace, "command.admission")? else {
            return Ok(Err("heavy_command_slot"));
        };
        // Count occupied slots across the entire range. A running command in
        // a higher slot still counts after the dynamic budget contracts.
        let mut active = 0;
        let mut slot = None;
        for index in 0..MAX_SLOTS {
            match bind_slot(namespace, &format!("command.{index}"))? {
                Some(candidate) if slot.is_none() && work == Work::Heavy => slot = Some(candidate),
                Some(_) => {}
                None => active += 1,
            }
        }
        if (exclusive && active > 0)
            || (work == Work::Heavy && active >= limits.heavy_slots(sample))
        {
            return Ok(Err("heavy_command_slot"));
        }
        return Ok(Ok(Permit {
            _slot: slot,
            _engine_startup: None,
            launch: None,
        }));
    }
    Ok(Ok(Permit {
        _slot: None,
        _engine_startup: None,
        launch: None,
    }))
}

/// Heavy slots in use and offered, read under the admission lock. `None` while another
/// admission decision holds the lock.
fn slot_usage(namespace: &str, limits: Limits, host: Host) -> Option<(usize, u8)> {
    let _decision = bind_slot(namespace, "command.admission").ok()??;
    let mut active = 0;
    for index in 0..MAX_SLOTS {
        match bind_slot(namespace, &format!("command.{index}")) {
            Ok(Some(_)) => {}
            _ => active += 1,
        }
    }
    Some((active, limits.heavy_slots(host)))
}

/// A refused heavy admission names how many slots are held and offered, so the owner sees
/// slot usage in the wait and in the time breakdown.
fn slot_wait(code: &'static str, namespace: &str, limits: Limits, exclusive: bool) -> WaitReason {
    if code != "heavy_command_slot" {
        return code.into();
    }
    match slot_usage(namespace, limits, Host::sample()) {
        Some((active, offered)) => {
            let mut reason = WaitReason::new(
                code,
                if exclusive {
                    format!("{active} heavy commands running; the rerun waits to run alone")
                } else {
                    format!("{active} of {offered} heavy command slots in use")
                },
            );
            reason.observations = json!({"slots_in_use":active,"slots_offered":offered});
            reason
        }
        None => code.into(),
    }
}

const SAMPLE_CYCLE: Duration = Duration::from_millis(250);
/// How often a queued engine start asks for a configured engine-start slot again. The slot is
/// shared by every Cortex process of this user and freed after each handshake; other
/// starters (short texts every 100 ms, new launches at once) take a freed slot first, so a
/// slower retry can lose it again and again behind starts that each take milliseconds.
/// A retry is one bind of an abstract socket; queued authority is still rechecked every
/// [`SAMPLE_CYCLE`].
const START_SLOT_RETRY: Duration = Duration::from_millis(25);
/// Active launch time available for a queued command. Measured pressure waits
/// pause this budget while cancellation and authority checks continue.
const COMMAND_ADMISSION_BOUND: Duration = Duration::from_secs(20 * 60);

/// Active launch budget for a command whose call already answered "queued".
pub(super) fn command_admission_bound() -> Duration {
    #[cfg(test)]
    return COMMAND_ADMISSION_BOUND_FIXTURE
        .try_with(|bound| *bound)
        .unwrap_or(COMMAND_ADMISSION_BOUND);
    #[cfg(not(test))]
    COMMAND_ADMISSION_BOUND
}
const STARTUP_RESERVE_KIB: u64 = 128 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Destination {
    group: Option<String>,
    configured_max: Option<u64>,
}

impl From<&crate::native_command_scope::Placement> for Destination {
    fn from(placement: &crate::native_command_scope::Placement) -> Self {
        Self {
            group: placement.group.clone(),
            configured_max: placement.configured_max(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HardLimit {
    Missing,
    Malformed,
    Unbounded,
    Finite { bytes: u64, current: Option<u64> },
}

impl HardLimit {
    fn read(path: &Path) -> Self {
        match fs::read_to_string(path.join("memory.max")) {
            Ok(raw) if raw.trim() == "max" => Self::Unbounded,
            Ok(raw) => raw
                .trim()
                .parse()
                .map_or(Self::Malformed, |bytes| Self::Finite {
                    bytes,
                    current: fs::read_to_string(path.join("memory.current"))
                        .ok()
                        .and_then(|current| current.trim().parse().ok()),
                }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Self::Missing,
            Err(_) => Self::Malformed,
        }
    }

    fn known(self) -> Option<(u64, u64)> {
        match self {
            Self::Finite {
                bytes,
                current: Some(current),
            } => Some((bytes, current)),
            _ => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Malformed => "malformed_or_unreadable",
            Self::Unbounded => "unbounded",
            Self::Finite { current: None, .. } => "current_unknown",
            Self::Finite { .. } => "finite",
        }
    }
}

fn high_events(path: &Path) -> Option<u64> {
    fs::read_to_string(path)
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("high ")?.trim().parse().ok())
}

#[derive(Clone, Debug)]
struct ControlGroup {
    level: usize,
    limit: HardLimit,
    pressure: [Option<f64>; 2],
    high: [Option<u64>; 2],
}

#[derive(Clone, Debug)]
struct CommandSample {
    host_total: Option<u64>,
    host_headroom: Option<u64>,
    host_pressure: [Option<f64>; 2],
    cpu_utilization: Option<f64>,
    groups: Vec<ControlGroup>,
    configured_max: Option<u64>,
}

fn command_pressure(text: &str) -> [Option<f64>; 2] {
    [pressure_avg10(text, "full"), pressure_avg10(text, "some")]
}

fn cgroup_relative(group: &str) -> Option<&Path> {
    let relative = Path::new(group.strip_prefix('/')?);
    relative
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
        .then_some(relative)
}

fn command_sample(
    root: &Path,
    destination: &Destination,
    meminfo: &str,
    pressure: &str,
) -> CommandSample {
    let mut groups = Vec::new();
    if let Some(path) = destination.group.as_deref().and_then(cgroup_relative) {
        let mut dir = root.join(path);
        let mut level = usize::from(destination.configured_max.is_some());
        loop {
            groups.push(ControlGroup {
                level,
                limit: HardLimit::read(&dir),
                pressure: command_pressure(
                    &fs::read_to_string(dir.join("memory.pressure")).unwrap_or_default(),
                ),
                high: ["memory.events.local", "memory.events"]
                    .map(|file| high_events(&dir.join(file))),
            });
            if dir == root {
                break;
            }
            dir.pop();
            level += 1;
        }
    }
    CommandSample {
        host_total: meminfo_kib(meminfo, "MemTotal:"),
        host_headroom: Memory::parse(meminfo, pressure).available_kib,
        host_pressure: command_pressure(pressure),
        cpu_utilization: None,
        groups,
        configured_max: destination.configured_max,
    }
}

impl CommandSample {
    fn read(destination: &Destination) -> Self {
        if fixed_measurements() {
            return Self {
                host_total: Some(FIXED_AVAILABLE_KIB),
                host_headroom: Some(FIXED_AVAILABLE_KIB),
                host_pressure: [Some(0.0), Some(0.0)],
                cpu_utilization: Some(0.0),
                groups: Vec::new(),
                configured_max: destination.configured_max,
            };
        }
        let mut sample = command_sample(
            Path::new(CGROUP_ROOT),
            destination,
            &fs::read_to_string("/proc/meminfo").unwrap_or_default(),
            &fs::read_to_string("/proc/pressure/memory").unwrap_or_default(),
        );
        sample.cpu_utilization = cpu_utilization();
        sample
    }

    fn observations(&self, previous: Option<&Self>) -> Value {
        let groups: Vec<_> = self
            .groups
            .iter()
            .map(|g| {
                let prior =
                    previous.and_then(|sample| sample.groups.iter().find(|p| p.level == g.level));
                let growth = |index: usize| {
                    g.high[index]?
                        .checked_sub(prior?.high[index]?)
                        .filter(|delta| *delta > 0)
                };
                json!({"ancestor_depth":g.level,"hard_limit":g.limit.label(), "limit_bytes":g.limit.known().map(|p|p.0), "current_bytes":g.limit.known().map(|p|p.1),
                "high_local_delta":growth(0),"high_hierarchical_delta":growth(1)})
            })
            .collect();
        json!({"host_mem_total_kib":self.host_total,"host_mem_available_kib":self.host_headroom,
            "configured_scope_max_bytes":self.configured_max,
            "host_cpu_utilization_percent":self.cpu_utilization,
            "cpu_launch_threshold_percent":cpu::BUSY_PERCENT,
            "destination_or_ancestry_observed":!self.groups.is_empty(),"groups":groups})
    }

    fn pressures(&self) -> impl Iterator<Item = (Option<usize>, [Option<f64>; 2])> + '_ {
        std::iter::once((None, self.host_pressure))
            .chain(self.groups.iter().map(|g| (Some(g.level), g.pressure)))
    }

    fn reason(&self, limits: Limits, work: Work, startup_kib: u64) -> Option<WaitReason> {
        let label = |depth: Option<usize>| match depth {
            None => "host".to_owned(),
            Some(0) => "destination cgroup".to_owned(),
            Some(depth) => format!("cgroup ancestor {depth}"),
        };
        let thresholds = if work == Work::Light {
            [10.0, 40.0]
        } else {
            [5.0, 20.0]
        };
        let pressure = self
            .pressures()
            .flat_map(|(depth, raw)| {
                raw.into_iter().enumerate().filter_map(move |(kind, avg)| {
                    let value = avg?;
                    let threshold = thresholds[kind];
                    (value >= threshold).then_some((depth, kind, value, threshold))
                })
            })
            .max_by(|a, b| (a.2 / a.3).total_cmp(&(b.2 / b.3)));
        if let Some((depth, kind, value, threshold)) = pressure {
            let metric = ["full", "some"][kind];
            return Some(WaitReason::new(
                "memory_psi",
                format!(
                    "Memory PSI at {}: {metric} {value:.2}% ≥ {threshold:.0}%",
                    label(depth),
                ),
            ));
        }
        let bounded = self
            .groups
            .iter()
            .filter_map(|g| {
                let (bytes, current) = g.limit.known()?;
                Some((label(Some(g.level)), bytes, current))
            })
            .chain(
                self.configured_max
                    .map(|bytes| ("configured command scope".to_owned(), bytes, 0)),
            );
        let headroom = self
            .host_headroom
            .map(|kib| ("host".to_owned(), kib))
            .into_iter()
            .chain(
                bounded
                    .clone()
                    .map(|(name, bytes, current)| (name, bytes.saturating_sub(current) / 1024)),
            )
            .min_by_key(|(_, kib)| *kib);
        let floor = if work == Work::Light {
            limits.critical_kib
        } else {
            limits.heavy_kib
        };
        let reserve = floor.saturating_add(startup_kib);
        if let Some((name, kib)) = headroom.filter(|(_, kib)| *kib < reserve) {
            return Some(WaitReason::new(
                "memory_reserve",
                format!(
                    "Memory at {name}: {:.1} MiB available, {:.1} MiB reserve",
                    kib as f64 / 1024.0,
                    reserve as f64 / 1024.0,
                ),
            ));
        }
        let host = self
            .host_total
            .zip(self.host_headroom)
            .map(|(total, available)| {
                (
                    "host".to_owned(),
                    total.saturating_mul(1024),
                    total.saturating_sub(available).saturating_mul(1024),
                )
            });
        for (name, bytes, current) in host.into_iter().chain(bounded) {
            let projected = u128::from(current) + u128::from(startup_kib) * 1024;
            if bytes > 0 && projected * 5 >= u128::from(bytes) * 4 {
                return Some(WaitReason::new("memory_hard_limit", format!(
                    "Memory at {name}: {:.1}% used including startup reservations (80% launch threshold)",
                    projected as f64 * 100.0 / bytes as f64
                )));
            }
        }
        None
    }

    fn quiet(&self) -> bool {
        self.pressures().all(|(_, [full, some])| {
            full.is_none_or(|value| value < 1.0) && some.is_none_or(|value| value < 5.0)
        })
    }
}

#[derive(Clone)]
pub(super) struct WaitReason {
    code: &'static str,
    detail: String,
    phase: &'static str,
    observations: Value,
}

impl WaitReason {
    fn new(code: &'static str, detail: String) -> Self {
        Self {
            code,
            detail,
            phase: code,
            observations: Value::Null,
        }
    }
}

impl From<&'static str> for WaitReason {
    fn from(code: &'static str) -> Self {
        Self::new(code, code.into())
    }
}

fn cpu_busy(utilization: Option<f64>) -> Option<f64> {
    utilization.filter(|&value| value >= cpu::BUSY_PERCENT)
}

fn cpu_wait(utilization: f64) -> WaitReason {
    let threshold = cpu::BUSY_PERCENT;
    let mut reason = WaitReason::new(
        CPU_BUSY,
        format!("CPU utilization across all cores: {utilization:.1}% ≥ {threshold:.0}%"),
    );
    reason.observations = json!({
        "host_cpu_utilization_percent": utilization,
        "cpu_launch_threshold_percent": threshold,
    });
    reason
}

fn measured_pressure(code: &str) -> bool {
    code == CPU_BUSY || code.starts_with("memory_")
}

#[derive(Default)]
struct Recovery {
    last: Option<String>,
    host: RecoveryMetrics,
    host_total_observed: bool,
    groups: std::collections::BTreeMap<usize, RecoveryMetrics>,
}

impl Recovery {
    fn evaluate(
        &mut self,
        _now: Instant,
        sample: &CommandSample,
        limits: Limits,
        work: Work,
        reserved: u64,
    ) -> Option<WaitReason> {
        let refusal = sample.reason(limits, work, reserved);
        if let Some(reason) = &refusal {
            // A startup reservation alone cannot latch pressure, but a pending
            // recovery still needs to observe this sample before we return it.
            if reserved == 0 || sample.reason(limits, work, 0).is_some() {
                self.last = Some(reason.detail.clone());
                self.host_total_observed |= sample.host_total.is_some();
                self.host
                    .observe(sample.host_headroom.is_some(), sample.host_pressure);
                for group in &sample.groups {
                    self.groups
                        .entry(group.level)
                        .or_default()
                        .observe(group.limit.known().is_some(), group.pressure);
                }
                return refusal;
            }
        }
        if let Some(last) = &self.last {
            let complete = (!self.host_total_observed || sample.host_total.is_some())
                && self
                    .host
                    .present(sample.host_headroom.is_some(), sample.host_pressure)
                && self.groups.iter().all(|(level, required)| {
                    sample.groups.iter().any(|g| {
                        g.level == *level
                            && required.present(
                                g.limit.known().is_some() || g.limit == HardLimit::Unbounded,
                                g.pressure,
                            )
                    })
                });
            if !complete || !sample.quiet() {
                if refusal.is_some() {
                    return refusal;
                }
                return Some(WaitReason::new(
                    "memory_recovering",
                    format!("Waiting for memory pressure to clear; last measurement: {last}",),
                ));
            }
        }
        *self = Self::default();
        refusal
    }
}

struct SampleCycle {
    destination: Destination,
    measured: Option<CommandSample>,
    observations: Value,
    recovery: [Recovery; 2],
}

impl SampleCycle {
    fn new(destination: Destination) -> Self {
        Self {
            destination,
            measured: None,
            observations: Value::Null,
            recovery: Default::default(),
        }
    }

    fn measure(&mut self, sample: CommandSample) {
        self.observations = sample.observations(self.measured.as_ref());
        self.measured = Some(sample);
    }
}

fn with_cycle<T>(destination: &Destination, f: impl FnOnce(&mut SampleCycle) -> T) -> T {
    // At most an inherited target and a scope parent per service. Actual scope leaves
    // are short lived and are read without entering this cache.
    static CYCLES: Mutex<[Option<SampleCycle>; 2]> = Mutex::new([None, None]);
    let mut cycles = CYCLES.lock().unwrap_or_else(|e| e.into_inner());
    let entry = &mut cycles[usize::from(destination.configured_max.is_some())];
    if entry
        .as_ref()
        .is_none_or(|entry| &entry.destination != destination)
    {
        *entry = Some(SampleCycle::new(destination.clone()));
    }
    f(entry.as_mut().unwrap())
}

struct Launch {
    placement: crate::native_command_scope::Placement,
    startup: Option<UnixDatagram>,
}

fn reserve_startup(namespace: &str) -> CoreResult<(UnixDatagram, u64)> {
    // Publish before measuring so simultaneous decisions in different service
    // processes see each other's pending memory. Closing the socket returns the
    // reservation, including after cancellation or a service crash.
    let mut index = 0u64;
    let startup = loop {
        if let Some(socket) = bind_slot(namespace, &format!("r{index}"))? {
            break socket;
        }
        index += 1;
    };
    let sockets = fs::read("/proc/net/unix")?;
    let prefix = format!("@{namespace}.r");
    let count = sockets
        .split(|&b| b == b'\n')
        .filter(|line| {
            let path = line
                .split(|b| b.is_ascii_whitespace())
                .filter(|field| !field.is_empty())
                .nth(7);
            path.and_then(|name| name.strip_prefix(prefix.as_bytes()))
                .is_some_and(|id| !id.is_empty() && id.iter().all(u8::is_ascii_digit))
        })
        .count() as u64;
    if count == 0 {
        return Err(CoreError::Refused("resource_admission_unavailable"));
    }
    Ok((startup, count.saturating_mul(STARTUP_RESERVE_KIB)))
}

fn try_command_launch(
    placement: &crate::native_command_scope::Placement,
    limits: Limits,
    work: Work,
    namespace: &str,
    cycle: &mut SampleCycle,
    sample: impl FnOnce() -> CommandSample,
) -> CoreResult<Result<Launch, WaitReason>> {
    let (startup, reserved) = reserve_startup(namespace)?;
    let now = Instant::now();
    let index = usize::from(work != Work::Light);
    cycle.measure(sample());
    #[cfg(test)]
    if COMMAND_NAMESPACE_FIXTURE
        .try_with(|ns| ns == namespace)
        .unwrap_or(false)
        && bind_slot(namespace, "fixture.contention")?.is_none()
    {
        return Ok(Err(WaitReason::new(
            "heavy_command_slot",
            "Waiting for a command slot".into(),
        )));
    }
    #[cfg(test)]
    if COMMAND_NAMESPACE_FIXTURE
        .try_with(|ns| ns == namespace)
        .unwrap_or(false)
        && bind_slot(namespace, "fixture.pressure")?.is_none()
    {
        cycle.measured.as_mut().unwrap().host_headroom = Some(0);
        cycle.observations["host_mem_available_kib"] = json!(0);
    }
    let sample = cycle.measured.as_ref().unwrap();
    if let Some(mut reason) = cycle.recovery[index]
        .evaluate(now, sample, limits, work, reserved)
        .or_else(|| cpu_busy(sample.cpu_utilization).map(cpu_wait))
    {
        reason.observations = cycle.observations.clone();
        reason.observations["startup_reserved_kib"] = json!(reserved);
        return Ok(Err(reason));
    }
    Ok(Ok(Launch {
        placement: placement.clone(),
        startup: Some(startup),
    }))
}

impl Permit {
    pub(super) fn placement(&self) -> Option<&crate::native_command_scope::Placement> {
        self.launch.as_ref().map(|launch| &launch.placement)
    }

    pub(super) fn released(&mut self) {
        let Some(launch) = self.launch.take() else {
            return;
        };
        let Some(startup) = launch.startup else {
            return;
        };
        // Keep only this short reservation after release, never a lifetime slot.
        // On refusal before release the descriptor is dropped with the permit.
        tokio::spawn(async move {
            tokio::time::sleep(SAMPLE_CYCLE).await;
            drop(startup);
        });
    }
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
            return Err(CoreError::Refused("runtime_stopped"));
        }
        let retry = match try_admit(Host::sample, limits, Work::Heavy, &namespace)? {
            Ok(permit) => {
                if *cancel.borrow() {
                    return Err(CoreError::Refused("runtime_stopped"));
                }
                return Ok(permit);
            }
            Err(_) => SAMPLE_CYCLE,
        };
        tokio::select! {
            _ = tokio::time::sleep(retry) => {},
            changed = cancel.changed() => { if changed.is_err() { return Err(CoreError::Refused("stop_origin_unknown")); } }
        }
    }
}

/// A verifier waits for observed resource recovery before creating its slice.
pub(crate) async fn slice_headroom(
    cancel: &tokio::sync::watch::Receiver<bool>,
) -> CoreResult<Option<(Duration, &'static str)>> {
    headroom_wait(Limits::host(), Host::sample_engine, SAMPLE_CYCLE, cancel).await
}

async fn headroom_wait(
    limits: Limits,
    source: impl Fn() -> Host,
    poll: Duration,
    cancel: &tokio::sync::watch::Receiver<bool>,
) -> CoreResult<Option<(Duration, &'static str)>> {
    let started = tokio::time::Instant::now();
    let mut reason = None;
    let mut cancel = cancel.clone();
    loop {
        if *cancel.borrow() {
            return Err(CoreError::Refused("stop_origin_unknown"));
        }
        match limits.launch_pressure(source(), Work::Heavy, STARTUP_RESERVE_KIB) {
            None => return Ok(reason.map(|reason| (started.elapsed(), reason))),
            Some(seen) => reason = Some(seen),
        }
        tokio::select! {
            _ = tokio::time::sleep(poll) => {},
            _ = async {
                if cancel.wait_for(|pending| *pending).await.is_err() {
                    std::future::pending::<()>().await;
                }
            } => return Err(CoreError::Refused("stop_origin_unknown"))
        }
    }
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
    admit_mode(executor, task, assignment, epoch, work, false, authorize).await
}

/// [`admit`] with `exclusive` set for a rerun that must not share the host with another
/// heavy command: it waits (same recorded wait, authority recheck and bound) until no heavy
/// slot is held, and still honors the memory-pressure gate.
pub(super) async fn admit_mode<F>(
    executor: &Arc<StoreExecutor>,
    task: &str,
    assignment: Option<&str>,
    epoch: i64,
    work: Work,
    exclusive: bool,
    authorize: impl Fn() -> F,
) -> CoreResult<Permit>
where
    F: Future<Output = CoreResult<()>> + Send,
{
    admit_timed(
        executor,
        task,
        assignment,
        epoch,
        work,
        exclusive,
        None,
        |_| authorize(),
    )
    .await
    .map(|(permit, _)| permit)
}

/// Continues checking authority and gives the caller its elapsed pressure wait on
/// every check. Handshake-slot contention still spends the caller's budget.
pub(super) async fn admit_engine<F>(
    executor: &Arc<StoreExecutor>,
    task: &str,
    assignment: Option<&str>,
    epoch: i64,
    proposal: Option<&str>,
    authorize: impl Fn(Duration) -> F,
) -> CoreResult<(Permit, Duration)>
where
    F: Future<Output = CoreResult<()>> + Send,
{
    admit_timed(
        executor,
        task,
        assignment,
        epoch,
        Work::Engine,
        false,
        proposal,
        authorize,
    )
    .await
}

async fn admit_timed<F>(
    executor: &Arc<StoreExecutor>,
    task: &str,
    assignment: Option<&str>,
    epoch: i64,
    work: Work,
    exclusive: bool,
    proposal: Option<&str>,
    authorize: impl Fn(Duration) -> F,
) -> CoreResult<(Permit, Duration)>
where
    F: Future<Output = CoreResult<()>> + Send,
{
    let namespace = admission_namespace();
    let limits = Limits::host();
    wait_for_admission_timed(
        executor,
        task,
        assignment,
        epoch,
        proposal,
        authorize,
        || {
            let source = if work == Work::Engine {
                Host::sample_engine
            } else {
                Host::sample
            };
            let mut measured = None;
            try_admit_mode(
                || {
                    let host = source();
                    measured = Some(host);
                    host
                },
                limits,
                work,
                &namespace,
                exclusive,
            )
            .map(|admitted| {
                admitted.map_err(|code| match (code, measured) {
                    ("memory_critical" | "memory_headroom" | "memory_hard_limit", Some(host)) => {
                        memory_wait(code, host.memory, limits)
                    }
                    (CPU_BUSY, Some(host)) => {
                        host.cpu_utilization.map_or_else(|| code.into(), cpu_wait)
                    }
                    _ => slot_wait(code, &namespace, limits, exclusive),
                })
            })
        },
    )
    .await
}

pub(super) fn worker_memory_pressure() -> Option<WaitReason> {
    let limits = Limits::host();
    let memory = Host::sample_engine().memory;
    limits
        .pressure(memory, Work::Engine)
        .map(|code| memory_wait(code, memory, limits))
}

fn memory_wait(code: &'static str, memory: Memory, limits: Limits) -> WaitReason {
    let floor = if code == "memory_critical" {
        limits.critical_kib
    } else {
        limits.heavy_kib
    };
    let (phase, detail) = match memory.available_kib {
        _ if code == "memory_hard_limit" => (
            "projected_usage",
            "Memory including launch reservations reaches the 80% launch threshold".to_owned(),
        ),
        Some(available) if available < floor => (
            "low_headroom",
            format!(
                "Available memory {:.1} MiB is below the {:.1} MiB launch floor",
                available as f64 / 1024.0,
                floor as f64 / 1024.0
            ),
        ),
        _ if code == "memory_critical" => (
            "critical_pressure",
            "Full memory PSI exceeds the launch threshold".to_owned(),
        ),
        _ => (
            "pressure_hold",
            "Waiting for a fresh reading with sufficient headroom and low memory PSI".to_owned(),
        ),
    };
    let mut reason = WaitReason::new(code, detail);
    reason.phase = phase;
    reason.observations = json!({"available_kib":memory.available_kib, "critical_floor_kib":limits.critical_kib,
        "heavy_floor_kib":limits.heavy_kib, "full_psi_avg10":memory.full_avg10, "some_psi_avg10":memory.some_avg10,
        "pressure_hold":memory.pressure_hold,"launch_margin_kib":memory.launch_margin_kib,"phase":phase});
    reason
}

#[cfg(test)]
pub(super) fn fixture_worker_memory_pressure(available_kib: u64) -> Option<WaitReason> {
    let memory = Memory {
        available_kib: Some(available_kib),
        ..Memory::default()
    };
    let limits = Limits::host();
    limits
        .pressure(memory, Work::Engine)
        .map(|code| memory_wait(code, memory, limits))
}

pub(super) async fn wait_for_worker_memory<F>(
    executor: &Arc<StoreExecutor>,
    task: &str,
    assignment: &str,
    epoch: i64,
    authorize: impl Fn() -> F,
    pressure: impl Fn() -> Option<WaitReason>,
) -> CoreResult<()>
where
    F: Future<Output = CoreResult<()>> + Send,
{
    wait_for_admission(executor, task, Some(assignment), epoch, authorize, || {
        Ok(pressure().map_or(Ok(()), Err))
    })
    .await
}

async fn wait_for_admission<T, F, R>(
    executor: &Arc<StoreExecutor>,
    task: &str,
    assignment: Option<&str>,
    epoch: i64,
    authorize: impl Fn() -> F,
    try_launch: impl Fn() -> CoreResult<Result<T, R>>,
) -> CoreResult<T>
where
    F: Future<Output = CoreResult<()>> + Send,
    R: Into<WaitReason>,
{
    wait_for_admission_timed(
        executor,
        task,
        assignment,
        epoch,
        None,
        |_| authorize(),
        try_launch,
    )
    .await
    .map(|(permit, _)| permit)
}

#[derive(Default)]
struct MemoryWait {
    accumulated: Duration,
    since: Option<tokio::time::Instant>,
}

impl MemoryWait {
    fn observe(&mut self, waiting: bool) {
        if waiting {
            self.since.get_or_insert_with(tokio::time::Instant::now);
        } else if let Some(since) = self.since.take() {
            self.accumulated += since.elapsed();
        }
    }

    fn elapsed(&self) -> Duration {
        self.accumulated + self.since.map_or(Duration::ZERO, |since| since.elapsed())
    }
}

async fn wait_for_admission_timed<T, F, R>(
    executor: &Arc<StoreExecutor>,
    task: &str,
    assignment: Option<&str>,
    epoch: i64,
    proposal: Option<&str>,
    authorize: impl Fn(Duration) -> F,
    try_launch: impl Fn() -> CoreResult<Result<T, R>>,
) -> CoreResult<(T, Duration)>
where
    F: Future<Output = CoreResult<()>> + Send,
    R: Into<WaitReason>,
{
    let mut memory_wait = MemoryWait::default();
    let mut notice: Option<(Notice, (&'static str, &'static str))> = None;
    let mut authorized: Option<tokio::time::Instant> = None;
    loop {
        if authorized.is_none_or(|at| at.elapsed() >= SAMPLE_CYCLE) {
            authorize(memory_wait.elapsed()).await?;
            authorized = Some(tokio::time::Instant::now());
        }
        match try_launch()? {
            Ok(permit) => {
                memory_wait.observe(false);
                if let Some((notice, _)) = notice.take() {
                    notice.finish().await?;
                }
                authorize(memory_wait.elapsed()).await?;
                return Ok((permit, memory_wait.elapsed()));
            }
            Err(reason) => {
                let reason = reason.into();
                let code = reason.code;
                memory_wait.observe(measured_pressure(code));
                let phase = (code, reason.phase);
                if notice.as_ref().is_none_or(|(_, last)| *last != phase) {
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
                    let proposal = proposal.map(str::to_owned);
                    receive(executor.write(move |db| {
                        let (_, revision) = lifecycle::domain::task_tx(db, &task)?;
                        lifecycle::event_tx(
                            db,
                            &task,
                            "NATIVE_RESOURCE_WAITING",
                            json!({
                                "wait_id":id, "assignment_ref":assignment, "owner_epoch":epoch,
                                "revision":revision, "reason":code,
                                "detail":(reason.detail != code).then_some(reason.detail),
                                "measurements":reason.observations, "consultation_proposal":proposal
                            }),
                        )?;
                        Ok(())
                    })?)
                    .await?;
                    notice = Some((wait, phase));
                }
                let interval = if code == "engine_start_slot" {
                    START_SLOT_RETRY
                } else if code == "heavy_command_slot" || measured_pressure(code) {
                    SAMPLE_CYCLE
                } else {
                    Duration::from_secs(1)
                };
                tokio::time::sleep(interval).await;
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

#[derive(Clone, PartialEq)]
pub(super) struct CommandFence {
    identity: channels::Identity,
    mode: String,
    revision: i64,
    scopes: Vec<String>,
    denials: Vec<String>,
}

impl CommandFence {
    fn read(db: &rusqlite::Connection, credential: &channels::Credential) -> CoreResult<Self> {
        use rusqlite::OptionalExtension;
        let identity =
            channels::authenticate(db, &credential.channel_id, credential.secret(), true)?;
        let task = &identity.task;
        let raw: Option<String> = db
            .query_row(
                "SELECT scope_json FROM runtime_nodes WHERE task_id=? AND assignment_ref=?",
                (task, &identity.assignment),
                |row| row.get(0),
            )
            .optional()?;
        let scopes = cortex_core::scheduler::policy::effective_scope_tx(
            db,
            task,
            identity.assignment.as_deref(),
            raw.as_deref().unwrap_or("[]"),
        )?;
        let mode = cortex_core::access::current(db, task)?;
        let (_, revision) = lifecycle::domain::task_tx(db, task)?;
        let denials = crate::native_commands::denials(db, task)?;
        Ok(Self {
            identity,
            mode,
            revision,
            scopes,
            denials,
        })
    }

    pub(super) async fn capture(
        executor: &StoreExecutor,
        credential: &channels::Credential,
        expected: &channels::Identity,
        mode: &str,
    ) -> CoreResult<Self> {
        let c = credential.clone();
        let fence = receive(executor.read(move |db| Self::read(db, &c))?).await?;
        if fence.identity != *expected || fence.mode != mode {
            return Err(CoreError::Refused("channel_or_access_changed"));
        }
        Ok(fence)
    }

    pub(super) fn check_tx(
        &self,
        db: &rusqlite::Connection,
        credential: &channels::Credential,
    ) -> CoreResult<()> {
        if Self::read(db, credential)? != *self {
            return Err(CoreError::Refused("channel_or_access_changed"));
        }
        Ok(())
    }

    pub(super) async fn check(
        &self,
        executor: &StoreExecutor,
        credential: &channels::Credential,
    ) -> CoreResult<()> {
        let (fence, c) = (self.clone(), credential.clone());
        receive(executor.read(move |db| fence.check_tx(db, &c))?).await
    }
}

#[cfg(test)]
tokio::task_local! {
    pub(super) static COMMAND_NAMESPACE_FIXTURE: String;
    /// A shorter admission bound, so a test reaches the timeout without waiting 20 min.
    pub(super) static COMMAND_ADMISSION_BOUND_FIXTURE: Duration;
    /// An explicitly configured engine-start slot count for tests.
    pub(super) static ENGINE_START_SLOTS_FIXTURE: u8;
}

/// Keeps a test's admission fixtures for a launch the caller moves onto its own task.
#[cfg(test)]
pub(super) fn carry_fixtures<F>(
    launch: F,
) -> std::pin::Pin<Box<dyn Future<Output = F::Output> + Send>>
where
    F: Future + Send + 'static,
{
    let namespace = COMMAND_NAMESPACE_FIXTURE.try_with(Clone::clone).ok();
    let bound = COMMAND_ADMISSION_BOUND_FIXTURE
        .try_with(|bound| *bound)
        .ok();
    let launch: std::pin::Pin<Box<dyn Future<Output = F::Output> + Send>> = match bound {
        Some(bound) => Box::pin(COMMAND_ADMISSION_BOUND_FIXTURE.scope(bound, launch)),
        None => Box::pin(launch),
    };
    match namespace {
        Some(namespace) => Box::pin(COMMAND_NAMESPACE_FIXTURE.scope(namespace, launch)),
        None => launch,
    }
}

#[cfg(test)]
pub(super) fn hold_command_cycle_for_test(namespace: &str) -> UnixDatagram {
    bind_slot(namespace, "fixture.pressure").unwrap().unwrap()
}

#[cfg(test)]
pub(super) fn hold_command_contention_for_test(namespace: &str) -> UnixDatagram {
    bind_slot(namespace, "fixture.contention").unwrap().unwrap()
}

/// The broker signal is command-local and remains bound to the same request
/// while the outside route performs the original request in its monitor.
pub(super) fn check_wire_launch(
    request: Option<&cortex_engine::broker::CommandRequest>,
) -> CoreResult<()> {
    match request.and_then(cortex_engine::broker::CommandRequest::refusal) {
        Some(code) => Err(CoreError::Refused(code)),
        None => Ok(()),
    }
}

async fn wait_wire_launch_closed(
    request: Option<cortex_engine::broker::CommandRequest>,
) -> &'static str {
    match request {
        Some(request) => request.wait_until_closed().await,
        None => std::future::pending().await,
    }
}

type CommandCancellation = (
    tokio::sync::watch::Receiver<bool>,
    crate::native_owner_controls::StopOrigin,
);

async fn wait_cancellation(cancel: Option<CommandCancellation>) -> &'static str {
    if let Some((mut cancel, origin)) = cancel {
        if cancel.wait_for(|pending| *pending).await.is_ok() {
            return crate::native_owner_controls::requested_stop(&origin).code();
        }
    }
    std::future::pending().await
}

// A cancelled future may be dropped between polls. Clear both the parked
// request's memory pause and the local admission pause on every exit.
struct CommandMemoryPause<'a> {
    local: &'a cortex_engine::broker::CommandRequest,
    wire: Option<&'a cortex_engine::broker::CommandRequest>,
}

impl CommandMemoryPause<'_> {
    fn set(&self, waiting: bool) {
        self.local.set_waiting_for_memory(waiting);
        if let Some(wire) = self.wire {
            wire.set_waiting_for_memory(waiting);
        }
    }
}

impl Drop for CommandMemoryPause<'_> {
    fn drop(&mut self) {
        self.set(false);
    }
}

pub(super) async fn command_channel<F>(
    executor: &Arc<StoreExecutor>,
    identity: &channels::Identity,
    argv: &[String],
    placement: &crate::native_command_scope::Placement,
    payload_pid: Option<u32>,
    wire_cancel: Option<cortex_engine::broker::CommandRequest>,
    cancellation: Option<CommandCancellation>,
    authorize: impl Fn() -> F,
) -> CoreResult<Permit>
where
    F: Future<Output = CoreResult<()>> + Send,
{
    let namespace = admission_namespace();
    let limits = Limits::host();
    #[cfg(test)]
    let namespace = COMMAND_NAMESPACE_FIXTURE
        .try_with(Clone::clone)
        .unwrap_or(namespace);
    let bound = COMMAND_ADMISSION_BOUND;
    #[cfg(test)]
    let bound = COMMAND_ADMISSION_BOUND_FIXTURE
        .try_with(|bound| *bound)
        .unwrap_or(bound);

    let (_keep, local_closed) = tokio::sync::watch::channel(false);
    let local_budget = cortex_engine::broker::CommandRequest::new(local_closed, bound);
    if !local_budget.park(bound) {
        return Err(CoreError::Refused("command_admission_timeout"));
    }
    let pause = CommandMemoryPause {
        local: &local_budget,
        wire: wire_cancel.as_ref(),
    };
    let work = Work::command(argv);
    let planned = Destination::from(placement);
    let observed = payload_pid
        .and_then(crate::native_command_scope::observed_group)
        .filter(|group| cgroup_relative(group).is_some());
    let destination = observed.clone().map_or_else(
        || planned.clone(),
        |group| Destination {
            group: Some(group),
            configured_max: None,
        },
    );
    let local = Mutex::new(SampleCycle::new(destination.clone()));
    let waiting = wait_for_admission(
        executor,
        &identity.task,
        identity.assignment.as_deref(),
        identity.epoch,
        authorize,
        || {
            if work != Work::Light
                && !placement.isolates_controller(payload_pid.is_some(), observed.as_deref())
            {
                return Err(CoreError::Refused(
                    crate::native_command_scope::PLACEMENT_UNAVAILABLE,
                ));
            }
            let decide = |cycle: &mut SampleCycle| {
                try_command_launch(placement, limits, work, &namespace, cycle, || {
                    CommandSample::read(&destination)
                })
                .map(|result| {
                    result.map(|mut launch| {
                        if payload_pid.is_none() {
                            // This first gate allows supervisor preparation, not payload
                            // release. Slow preparation cannot hold the startup lease.
                            launch.startup.take();
                        }
                        Permit {
                            _slot: None,
                            _engine_startup: None,
                            launch: Some(launch),
                        }
                    })
                })
            };
            let decision = if destination == planned {
                with_cycle(&destination, decide)
            } else {
                decide(&mut local.lock().unwrap_or_else(|e| e.into_inner()))
            }?;
            pause.set(
                decision
                    .as_ref()
                    .is_err_and(|reason| measured_pressure(reason.code)),
            );
            Ok(decision)
        },
    );
    tokio::select! {
        biased;
        code = wait_wire_launch_closed(wire_cancel.clone()) => Err(CoreError::Refused(code)),
        reason = wait_cancellation(cancellation) => Err(CoreError::Refused(reason)),
        _ = local_budget.clone().wait_until_closed() => Err(CoreError::Refused("command_admission_timeout")),
        result = waiting => result,
    }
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
    if limits
        .launch_pressure(host, Work::Heavy, STARTUP_RESERVE_KIB)
        .is_some()
        || host.memory.full_avg10.is_some_and(|avg| avg >= 1.0)
        || host.cpu_pressure.is_some_and(|avg| avg >= 25.0)
    {
        return Ok(None);
    }
    Ok(bind_slot(namespace, "git.fetch")?.map(|slot| Permit {
        _slot: Some(slot),
        _engine_startup: None,
        launch: None,
    }))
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
            cpu_utilization: Some(0.0),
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
    try_admit(
        Host::sample_engine,
        Limits::host(),
        Work::Engine,
        &namespace,
    )
    .map_err(|_| "resource_admission_unavailable")?
    .map_err(engine_wait_reason)
}

fn engine_wait_reason(reason: &'static str) -> &'static str {
    match reason {
        "engine_start_slot" => "engine_start_busy",
        CPU_BUSY => "waiting_for_cpu",
        _ => "waiting_for_memory",
    }
}

/// Admit a short text that has already cleared its provider policy. Keep the
/// same monotonic deadline as the wait reason changes.
pub(super) async fn short_text_engine_until(
    deadline: tokio::time::Instant,
) -> Result<Permit, &'static str> {
    short_text_engine_with(
        &admission_namespace(),
        Limits::host(),
        engine_start_slots(),
        Host::sample_engine,
        deadline,
    )
    .await
}

async fn short_text_engine_with(
    namespace: &str,
    limits: Limits,
    slots: Option<u8>,
    sample: impl Fn() -> Host,
    deadline: tokio::time::Instant,
) -> Result<Permit, &'static str> {
    use tokio::time::{sleep_until, Instant};
    let mut reason = "engine_start_busy";
    let unavailable = |_| "resource_admission_unavailable";
    let mut turn = None;
    while Instant::now() < deadline {
        let candidate = if let Some(slots) = slots {
            if turn.is_none() {
                turn = bind_slot(namespace, ENGINE_ADMISSION_TURN).map_err(unavailable)?;
            }
            match &turn {
                Some(turn) => try_engine_start(namespace, turn, slots)
                    .map_err(unavailable)?
                    .map(Some),
                None => None,
            }
        } else {
            Some(None)
        };
        reason = match candidate {
            Some(slot) => {
                match engine_headroom(namespace, slot, &sample, limits).map_err(unavailable)? {
                    Ok(permit) => return Ok(permit),
                    Err(code) => engine_wait_reason(code),
                }
            }
            None => engine_wait_reason("engine_start_slot"),
        };
        let retry = if reason == "engine_start_busy" {
            START_SLOT_RETRY
        } else {
            SAMPLE_CYCLE
        };
        sleep_until((Instant::now() + retry).min(deadline)).await;
    }
    Err(reason)
}

#[cfg(test)]
pub(crate) async fn short_text_admission_fixture(
    namespace: &str,
    available_kib: impl Fn() -> u64,
    deadline: tokio::time::Instant,
) -> Result<Permit, &'static str> {
    short_text_engine_with(
        namespace,
        Limits {
            critical_kib: 512 * 1024,
            heavy_kib: 1536 * 1024,
            slots: None,
            auto_max: DEFAULT_AUTO_MAX,
        },
        engine_start_slots().or(Some(1)),
        || Host {
            memory: Memory {
                available_kib: Some(available_kib()),
                ..Memory::default()
            },
            cpus: 8,
            cpu_pressure: Some(0.0),
            cpu_utilization: Some(0.0),
        },
        deadline,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn poll_pending(future: std::pin::Pin<&mut impl Future>) {
        use std::task::{Context, Waker};
        assert!(future
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending());
    }

    // Wait for the kernel address to clear, including copies inherited by
    // other tests' fork/exec. A connect probe never binds the address itself.
    fn wait_for_socket_release(namespace: &str, name: &str) {
        let address = SocketAddr::from_abstract_name(format!("{namespace}.{name}")).unwrap();
        assert!(
            eventually(|| {
                match UnixDatagram::unbound().unwrap().connect_addr(&address) {
                    Ok(()) => None,
                    Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => Some(()),
                    Err(error) => panic!("checking {name} failed: {error}"),
                }
            })
            .is_some(),
            "{name} was not released"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn short_text_reaches_its_prompt_after_slot_or_memory_recovers() {
        use std::cell::Cell;
        use tokio::time::{sleep, Instant};

        for busy in [true, false] {
            let namespace = format!("cortex.test.{}", crate::native_effects::identity().unwrap());
            let mut held = busy.then(|| bind_slot(&namespace, "engine.0").unwrap().unwrap());
            let ample = 16 * 1024 * 1024;
            let available = Cell::new(if busy { ample } else { 64 * 1024 });
            let asked = Cell::new(false);
            let budget = Duration::from_secs(2);
            let started = Instant::now();
            let mut answer = Box::pin(async {
                let startup = short_text_admission_fixture(
                    &namespace,
                    || available.get(),
                    started + Duration::from_secs(120),
                )
                .await?;
                // This fake handshake/prompt is called only after the actual
                // admission policy has granted its real startup permit.
                drop(startup);
                asked.set(true);
                tokio::time::timeout(budget, async {
                    sleep(Duration::from_secs(1)).await;
                    "Recover the title"
                })
                .await
                .map_err(|_| "timeout")
            });
            poll_pending(answer.as_mut());
            assert!(!asked.get());
            if !busy {
                // Memory refusal must not keep the engine start slot locked.
                wait_for_socket_release(&namespace, "engine.0");
            }
            tokio::time::advance(Duration::from_secs(30)).await;
            drop(held.take());
            wait_for_socket_release(&namespace, "engine.0");
            available.set(ample);
            assert_eq!(answer.await, Ok("Recover the title"));
            assert!(asked.get());
            assert!(started.elapsed() > budget);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn short_text_uses_one_deadline_for_both_wait_reasons() {
        use tokio::time::{advance, Instant};
        let namespace = format!("cortex.test.{}", crate::native_effects::identity().unwrap());
        let held = bind_slot(&namespace, "engine.0").unwrap().unwrap();
        let started = Instant::now();
        let deadline = started + Duration::from_secs(120);
        let mut waiting = Box::pin(short_text_admission_fixture(
            &namespace,
            || 64 * 1024,
            deadline,
        ));
        poll_pending(waiting.as_mut());
        advance(Duration::from_secs(110)).await;
        drop(held);
        wait_for_socket_release(&namespace, "engine.0");
        poll_pending(waiting.as_mut());
        advance(Duration::from_secs(10)).await;
        assert_eq!(waiting.await.err(), Some("waiting_for_memory"));
        assert_eq!(Instant::now(), deadline);
        wait_for_socket_release(&namespace, "engine.0");
        wait_for_socket_release(&namespace, ENGINE_ADMISSION_TURN);
        let limits = Limits {
            critical_kib: 512 * 1024,
            heavy_kib: 1536 * 1024,
            slots: None,
            auto_max: DEFAULT_AUTO_MAX,
        };
        assert!(try_admit(
            || sample(16, 0.0, 8, None),
            limits,
            Work::Engine,
            &namespace
        )
        .unwrap()
        .is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn short_text_priority_blocks_only_new_starts_and_cancellation_releases_it() {
        use tokio::time::Instant;
        ENGINE_START_SLOTS_FIXTURE
            .scope(2, async {
                let namespace =
                    format!("cortex.test.{}", crate::native_effects::identity().unwrap());
                let limits = Limits {
                    critical_kib: 512 * 1024,
                    heavy_kib: 1536 * 1024,
                    slots: None,
                    auto_max: DEFAULT_AUTO_MAX,
                };
                let start = || {
                    try_admit(
                        || sample(16, 0.0, 8, None),
                        limits,
                        Work::Engine,
                        &namespace,
                    )
                    .unwrap()
                };
                let ongoing = start().ok().unwrap();
                wait_for_socket_release(&namespace, ENGINE_ADMISSION_TURN);
                let mut short = Box::pin(short_text_admission_fixture(
                    &namespace,
                    || 64 * 1024,
                    Instant::now() + Duration::from_secs(120),
                ));
                poll_pending(short.as_mut());
                assert!(bind_slot(&namespace, "engine.0").unwrap().is_none());
                wait_for_socket_release(&namespace, "engine.1");
                assert!(matches!(start(), Err("engine_start_slot")));
                drop(short);
                wait_for_socket_release(&namespace, ENGINE_ADMISSION_TURN);
                assert!(start().is_ok());
                drop(ongoing);
            })
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn permanent_short_text_admission_error_does_not_wait() {
        let started = tokio::time::Instant::now();
        let invalid_namespace = "x".repeat(128);
        assert_eq!(
            short_text_admission_fixture(
                &invalid_namespace,
                || panic!("a failed admission must not sample"),
                started + Duration::from_secs(120),
            )
            .await
            .err(),
            Some("resource_admission_unavailable")
        );
        assert_eq!(started.elapsed(), Duration::ZERO);
    }

    #[tokio::test]
    async fn engine_start_slot_is_acquired_before_sampling_resource_headroom() {
        ENGINE_START_SLOTS_FIXTURE
            .scope(1, async {
                let namespace =
                    format!("cortex.test.{}", crate::native_effects::identity().unwrap());
                let limits = Limits {
                    critical_kib: 512 * 1024,
                    heavy_kib: 1536 * 1024,
                    slots: None,
                    auto_max: DEFAULT_AUTO_MAX,
                };
                let start = || {
                    try_admit(
                        || sample(16, 0.0, 16, Some(0.0)),
                        limits,
                        Work::Engine,
                        &namespace,
                    )
                    .unwrap()
                };
                let startup = start().ok().unwrap();
                assert!(matches!(
                    try_admit(
                        || panic!("a competing startup sampled before acquiring the lock"),
                        limits,
                        Work::Engine,
                        &namespace,
                    )
                    .unwrap(),
                    Err("engine_start_slot")
                ));
                drop(startup);
                // Parallel tests can fork with a copy of the just-closed socket until
                // exec. Retry only that transient contention, not a headroom decision.
                let refused = eventually(|| {
                    match try_admit(
                        || sample(1, 0.0, 16, Some(0.0)),
                        limits,
                        Work::Engine,
                        &namespace,
                    )
                    .unwrap()
                    {
                        Err("engine_start_slot") => None,
                        decision => Some(decision.err()),
                    }
                });
                assert_eq!(refused, Some(Some("memory_headroom")));
                assert!(matches!(
                    eventually(|| match start() {
                        Err("engine_start_slot") => None,
                        decision => Some(decision),
                    }),
                    Some(Ok(_))
                ));
            })
            .await;
    }

    #[tokio::test]
    async fn sleeping_monitor_does_not_hold_command_launch_admission() {
        let namespace = format!("cortex.test.{}", crate::native_effects::identity().unwrap());
        let placement = crate::native_command_scope::Placement::select(false);
        let destination = Destination::from(&placement);
        let mut cycle = SampleCycle::new(destination.clone());
        let sample = || {
            command_sample(
                Path::new(CGROUP_ROOT),
                &Destination {
                    group: None,
                    configured_max: None,
                },
                "MemAvailable: 19398656 kB\nCached: 18000000 kB\n",
                "some avg10=0.00\nfull avg10=0.00\n",
            )
        };
        let limits = Limits {
            critical_kib: 512 * 1024,
            heavy_kib: 1536 * 1024,
            slots: Some(1),
            auto_max: 4,
        };
        let monitor = ["sh", "-c", "# docker monitor\nexec sleep 30"].map(str::to_owned);
        let mut admit =
            |work| try_command_launch(&placement, limits, work, &namespace, &mut cycle, sample);
        let search = ["rg", "-n", "MemoryHigh", "scripts/build-dev-deb.sh"].map(str::to_owned);
        let launch = admit(Work::command(&monitor)).unwrap().ok().unwrap();
        let mut permit = Permit {
            _slot: None,
            _engine_startup: None,
            launch: Some(launch),
        };
        let mut child = tokio::process::Command::new(&monitor[0])
            .args(&monitor[1..])
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let concurrent = admit(Work::Heavy)
            .unwrap()
            .ok()
            .expect("concurrent build with headroom");
        assert!(
            admit(Work::command(&search)).unwrap().is_ok(),
            "direct rg on a shell file waited behind the sleeping monitor"
        );
        drop(concurrent);
        permit.released();
        let second = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Ok(launch) = admit(Work::Heavy).unwrap() {
                    break launch;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("admission resumes after sampling while the monitor still sleeps");
        assert!(child.try_wait().unwrap().is_none());
        // A refusal after admission but before release drops the reservation
        // immediately, without a payload or a startup window.
        drop(second);
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if admit(Work::Heavy).unwrap().is_ok() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("a refused launch must release its startup lease");
        assert_eq!(
            cycle.measured.as_ref().unwrap().host_headroom,
            Some(19398656)
        );
        child.kill().await.unwrap();
    }

    #[tokio::test]
    async fn a_queued_engine_start_takes_the_slot_between_other_starts() {
        let identity = crate::native_effects::identity().unwrap();
        let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
        assert!(crate::hermetic::is_private_home(&home));
        let root = home.join(format!("resource-{identity}-start-slot"));
        std::fs::create_dir(&root).unwrap();
        let executor = tokio::task::spawn_blocking(move || {
            Arc::new(StoreExecutor::open(crate::native_runtime::key(&root).unwrap()).unwrap())
        })
        .await
        .unwrap();
        let owner = receive(
            executor
                .publication(|store| {
                    lifecycle::TaskMachine::new(store).create("t", "Start slot", "owner")
                })
                .unwrap(),
        )
        .await
        .unwrap();
        let limits = Limits {
            critical_kib: 512 * 1024,
            heavy_kib: 1536 * 1024,
            slots: None,
            auto_max: DEFAULT_AUTO_MAX,
        };
        let namespace = format!("cortex.test.{identity}");
        // Another service starts engines back to back: each handshake holds the slot
        // and the next start takes it again shortly after it is freed.
        let held = bind_slot(&namespace, "engine.0").unwrap().unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let competitor = std::thread::spawn({
            let (namespace, stop) = (namespace.clone(), stop.clone());
            move || {
                let mut held = Some(held);
                while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(140));
                    drop(held.take());
                    std::thread::sleep(Duration::from_millis(60));
                    held = bind_slot(&namespace, "engine.0").unwrap();
                }
            }
        });
        let authorized = std::sync::atomic::AtomicUsize::new(0);
        let started = Instant::now();
        let admitted = tokio::time::timeout(
            Duration::from_secs(2),
            ENGINE_START_SLOTS_FIXTURE.scope(
                1,
                wait_for_admission(
                    &executor,
                    "t",
                    None,
                    owner.epoch,
                    || {
                        authorized.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        async { Ok(()) }
                    },
                    || {
                        try_admit(
                            || sample(16, 0.0, 16, Some(0.0)),
                            limits,
                            Work::Engine,
                            &namespace,
                        )
                    },
                ),
            ),
        )
        .await;
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        drop(
            admitted
                .expect("a queued engine start lost every freed start slot")
                .unwrap(),
        );
        competitor.join().unwrap();
        // Authority is rechecked on the sample cycle, not on every slot retry, and
        // once more after admission.
        let cycles = started.elapsed().as_millis() / SAMPLE_CYCLE.as_millis() + 2;
        assert!(authorized.load(std::sync::atomic::Ordering::SeqCst) as u128 <= cycles + 1);
    }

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
            cpu_utilization: Some(0.0),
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
        // Memory above the heavy floor in 2 GiB units, cores in pairs, the auto ceiling.
        assert_eq!(limits.heavy_slots(sample(64, 0.0, 32, Some(0.0))), 6);
        assert_eq!(limits.heavy_slots(sample(16, 0.0, 8, Some(0.0))), 4);
        assert_eq!(limits.heavy_slots(sample(9, 0.0, 32, Some(0.0))), 3);
        assert_eq!(limits.heavy_slots(sample(2, 0.0, 32, Some(0.0))), 1);
        // This host: 16 cores, about 18 GiB available.
        assert_eq!(limits.heavy_slots(sample(18, 0.0, 16, Some(3.0))), 6);
        // Memory stalls: any sustained stall closes the budget unless 20 GiB is available,
        // where only a stall of 5% does.
        assert_eq!(limits.heavy_slots(sample(16, 1.0, 16, Some(0.0))), 1);
        assert_eq!(limits.heavy_slots(sample(64, 1.0, 32, Some(0.0))), 6);
        assert_eq!(limits.heavy_slots(sample(64, 5.0, 32, Some(0.0))), 1);
        // CPU pressure halves the budget from 25% and leaves one from 60%.
        assert_eq!(limits.heavy_slots(sample(64, 0.0, 32, Some(24.9))), 6);
        assert_eq!(limits.heavy_slots(sample(64, 0.0, 32, Some(25.0))), 3);
        assert_eq!(limits.heavy_slots(sample(16, 0.0, 6, Some(30.0))), 2);
        assert_eq!(limits.heavy_slots(sample(64, 0.0, 32, Some(60.0))), 1);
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
        assert_eq!(limits.heavy_slots(sample(64, 0.0, 10, Some(0.0))), 5);
        assert_eq!(limits.heavy_slots(sample(12, 0.0, 32, Some(0.0))), 5);
        assert_eq!(limits.heavy_slots(sample(64, 5.0, 32, Some(0.0))), 1);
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
        // Four cores offer two slots; 3 GiB available above the floor offers one.
        let ample = || sample(16, 0.0, 4, Some(0.0));
        let constrained = || sample(3, 0.0, 4, Some(0.0));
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
    fn an_exclusive_rerun_waits_until_no_other_heavy_command_holds_a_slot() {
        let limits = Limits {
            critical_kib: 512 * 1024,
            heavy_kib: 1536 * 1024,
            slots: Some(4),
            auto_max: DEFAULT_AUTO_MAX,
        };
        let namespace = format!(
            "cortex.test.{}.{}",
            std::process::id(),
            crate::native_effects::identity().unwrap()
        );
        let quiet = || sample(32, 0.0, 8, Some(0.0));
        let exclusive = |work| try_admit_mode(quiet, limits, work, &namespace, true).unwrap();
        // Alone on the host, both a heavy and a standard rerun are admitted.
        drop(exclusive(Work::Heavy).ok().expect("alone on the host"));
        assert!(eventually(|| exclusive(Work::Standard).ok()).is_some());
        let ordinary = || {
            // The just-finished exclusive check may still have a copy of the
            // command decision socket in a fork/exec. It cannot own it forever.
            eventually(
                || match try_admit(quiet, limits, Work::Heavy, &namespace).unwrap() {
                    Err("heavy_command_slot") => None,
                    decision => Some(decision),
                },
            )
            .expect("ordinary admission stayed busy despite free slots")
            .ok()
            .expect("a quiet host must admit ordinary work")
        };
        // Another heavy command, though slots remain free, holds the rerun back.
        let other = ordinary();
        assert_eq!(exclusive(Work::Heavy).err(), Some("heavy_command_slot"));
        assert_eq!(exclusive(Work::Standard).err(), Some("heavy_command_slot"));
        // An ordinary admission still shares the free slots.
        drop(ordinary());
        // The memory-pressure gate still applies to an exclusive rerun.
        drop(other);
        let low = || sample(1, 0.0, 8, Some(0.0));
        assert_eq!(
            try_admit_mode(low, limits, Work::Heavy, &namespace, true)
                .unwrap()
                .err(),
            Some("memory_headroom")
        );
        assert!(eventually(|| exclusive(Work::Heavy).ok()).is_some());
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
        for (second, full, some) in [(1, 0.0, 0.0), (2, 1.1, 0.0)] {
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
    fn host_memory_admission_requires_observed_recovery_after_missing_samples() {
        let limits = Limits {
            critical_kib: 512 * 1024,
            heavy_kib: 1536 * 1024,
            slots: Some(1),
            auto_max: 4,
        };
        let mut gate = PressureAdmission::new();
        let start = Instant::now();
        let mut held = |second: u64, host| {
            gate.sample(start + Duration::from_secs(second), limits, || host)
                .memory
                .pressure_hold
        };
        let quiet = sample(16, 0.0, 8, None);
        let mut missing_psi = quiet;
        missing_psi.memory.full_avg10 = None;
        let mut missing_headroom = quiet;
        missing_headroom.memory.available_kib = None;
        assert!(!held(0, Host::default()));
        assert!(held(1, sample(16, 7.0, 8, None)));
        assert!(held(2, missing_psi));
        assert!(held(12, Host::default()));
        assert!(held(22, missing_psi));
        assert!(held(32, missing_headroom));
        assert!(!held(42, quiet));
        assert!(!held(51, quiet));
        assert!(!held(52, quiet));

        // A system that never exposed PSI can still recover on headroom.
        let mut low = missing_psi;
        low.memory.available_kib = Some(1);
        assert!(held(53, low));
        assert!(!held(54, missing_psi));
        assert!(!held(64, missing_psi));
    }

    #[test]
    fn memory_wait_records_the_reading_and_distinguishes_headroom_from_pressure() {
        let limits = Limits {
            critical_kib: 512,
            heavy_kib: 1024,
            slots: None,
            auto_max: 4,
        };
        let mut memory = Memory {
            available_kib: Some(768),
            pressure_hold: true,
            full_avg10: Some(1.5),
            ..Memory::default()
        };
        let shortage = memory_wait("memory_headroom", memory, limits);
        assert_eq!(shortage.phase, "low_headroom");
        assert_eq!(shortage.observations["available_kib"], 768);
        assert_eq!(shortage.observations["heavy_floor_kib"], 1024);
        memory.available_kib = Some(4096);
        let recovering = memory_wait("memory_headroom", memory, limits);
        assert_eq!(recovering.phase, "pressure_hold");
        assert_eq!(recovering.observations["full_psi_avg10"], 1.5);
        assert_ne!(recovering.detail, shortage.detail);
    }

    #[test]
    fn parallel_starts_respect_eighty_percent_and_take_a_fresh_sample_on_recovery() {
        let limits = Limits {
            critical_kib: 1,
            heavy_kib: 1,
            slots: None,
            auto_max: 4,
        };
        let namespace = format!("cortex.test.{}", crate::native_effects::identity().unwrap());
        let placement = crate::native_command_scope::Placement::select(false);
        let destination = Destination {
            group: None,
            configured_max: None,
        };
        let mut cycle = SampleCycle::new(destination.clone());
        // Twenty percent free leaves no room for a new startup. Each live
        // reservation consumes another 128 MiB of the remaining launch budget.
        let mut admit = |free: u64| {
            try_command_launch(
                &placement,
                limits,
                Work::Heavy,
                &namespace,
                &mut cycle,
                || {
                    command_sample(
                        Path::new(CGROUP_ROOT),
                        &destination,
                        &format!("MemTotal: 10485760 kB\nMemAvailable: {free} kB\n"),
                        "",
                    )
                },
            )
            .unwrap()
        };
        let boundary = 10485760 / 5;
        let first = admit(boundary + 2 * STARTUP_RESERVE_KIB).ok().unwrap();
        assert_eq!(
            admit(boundary + 2 * STARTUP_RESERVE_KIB)
                .err()
                .unwrap()
                .code,
            "memory_hard_limit"
        );
        assert_eq!(admit(boundary).err().unwrap().code, "memory_hard_limit");
        let concurrent = admit(boundary + 16 * STARTUP_RESERVE_KIB)
            .ok()
            .expect("fresh recovered host admits the next start");
        drop((first, concurrent));
    }

    #[test]
    fn command_admission_startup_reservation_cannot_hide_missing_psi_during_recovery() {
        let limits = Limits {
            critical_kib: 512 * 1024,
            heavy_kib: 1536 * 1024,
            slots: Some(1),
            auto_max: 4,
        };
        let start = Instant::now();
        let mut recovery = Recovery::default();
        let mut reason = |second: u64, full, reserved| {
            let sample = CommandSample {
                host_total: None,
                host_headroom: Some(limits.critical_kib + STARTUP_RESERVE_KIB / 2),
                host_pressure: [full, Some(0.0)],
                cpu_utilization: None,
                groups: Vec::new(),
                configured_max: None,
            };
            recovery
                .evaluate(
                    start + Duration::from_secs(second),
                    &sample,
                    limits,
                    Work::Light,
                    reserved,
                )
                .map(|r| r.code)
        };
        assert_eq!(reason(0, Some(11.0), 0), Some("memory_psi"));
        assert_eq!(reason(1, None, 0), Some("memory_recovering"));
        assert_eq!(reason(2, None, STARTUP_RESERVE_KIB), Some("memory_reserve"));
        assert_eq!(reason(3, None, 0), Some("memory_recovering"));
        assert_eq!(reason(4, Some(0.0), 0), None);
        assert_eq!(reason(5, Some(0.0), 0), None);
        // A reservation on its own still ends immediately when released.
        assert_eq!(reason(6, None, STARTUP_RESERVE_KIB), Some("memory_reserve"));
        assert_eq!(reason(7, Some(0.0), 0), None);
    }

    #[test]
    fn command_admission_requires_fresh_ancestor_measurements_to_recover() {
        let limits = Limits {
            critical_kib: 512,
            heavy_kib: 1024,
            slots: Some(1),
            auto_max: 4,
        };
        let start = Instant::now();
        let mut recovery = Recovery::default();
        let mut reason = |second: u64, sample: &CommandSample| {
            recovery
                .evaluate(
                    start + Duration::from_secs(second),
                    sample,
                    limits,
                    Work::Heavy,
                    0,
                )
                .map(|r| r.code)
        };
        let mut sample = CommandSample {
            host_total: None,
            host_headroom: Some(8192),
            host_pressure: [Some(0.0), Some(0.0)],
            cpu_utilization: None,
            groups: vec![ControlGroup {
                level: 1,
                limit: HardLimit::Finite {
                    bytes: 4096 * 1024,
                    current: Some(0),
                },
                pressure: [Some(8.0), None],
                high: [None, None],
            }],
            configured_max: None,
        };
        assert_eq!(reason(0, &sample), Some("memory_psi"));
        sample.groups[0].pressure = [Some(2.0), None];
        assert_eq!(reason(1, &sample), Some("memory_recovering"));
        sample.groups[0].pressure = [None, None];
        assert_eq!(reason(3, &sample), Some("memory_recovering"));
        sample.groups[0].pressure = [Some(0.0), None];
        sample.groups[0].limit = HardLimit::Malformed;
        assert_eq!(reason(5, &sample), Some("memory_recovering"));
        sample.host_headroom = None;
        sample.groups[0].limit = HardLimit::Unbounded;
        assert_eq!(reason(7, &sample), Some("memory_recovering"));
        sample.host_headroom = None;
        assert_eq!(reason(9, &sample), Some("memory_recovering"));
        sample.host_headroom = Some(8192);
        assert_eq!(reason(11, &sample), None);
        assert_eq!(reason(13, &sample), None);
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

    #[test]
    fn command_admission_uses_actual_hard_limits_and_pressure_with_hysteresis() {
        struct Fixture(std::path::PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let fixture = Fixture(std::env::temp_dir().join(format!(
            "cortex-launch-cgroup-{}",
            crate::native_effects::identity().unwrap()
        )));
        let root = &fixture.0;
        fs::create_dir_all(root.join("app/command.scope")).unwrap();
        fs::create_dir_all(root.join("app/service")).unwrap();
        let write = |path, text| fs::write(root.join(path), text).unwrap();
        let mib = |mib: u64| mib * 1024 * 1024;
        let put_bytes =
            |path: &str, count| fs::write(root.join(path), mib(count).to_string()).unwrap();
        put_bytes("app/memory.max", 8192);
        put_bytes("app/memory.current", 2000);
        put_bytes("app/memory.high", 1024);
        put_bytes("app/memory.stat", 1024);
        write("app/memory.events.local", "high 20\n");
        write("app/memory.events", "high 100\n");
        write("app/command.scope/memory.max", "max\n");
        write(
            "app/service/memory.pressure",
            "some avg10=97.50\nfull avg10=90.00\n",
        );
        put_bytes("app/service/memory.max", 256);
        put_bytes("app/service/memory.current", 256);
        let host = "MemAvailable: 19398656 kB\nCached: 18000000 kB\n";
        let psi = "some avg10=0.00\nfull avg10=0.00\n";
        let planned = Destination {
            group: Some("/app".into()),
            configured_max: Some(mib(6144)),
        };
        let observed = Destination {
            group: Some("/app/command.scope".into()),
            configured_max: None,
        };
        let limits = Limits {
            critical_kib: 512 * 1024,
            heavy_kib: 1536 * 1024,
            slots: None,
            auto_max: 4,
        };
        assert!(command_sample(root, &planned, host, psi)
            .reason(limits, Work::Heavy, 0)
            .is_none());
        let earlier = command_sample(root, &observed, host, psi);
        assert!(earlier.reason(limits, Work::Heavy, 0).is_none());
        assert_eq!(earlier.groups[0].limit, HardLimit::Unbounded);
        assert_eq!(earlier.groups[2].limit, HardLimit::Missing);

        // These are post-growth observations of a shared ancestor, not a workload count.
        put_bytes("app/memory.current", 7292);
        write("app/memory.stat", "inactive_file 5000000000\n");
        write("app/memory.events.local", "high 23\n");
        write("app/memory.events", "high 110\n");
        let later = command_sample(root, &observed, host, psi);
        let mut recovery = Recovery::default();
        let t = Instant::now();
        let reason = recovery
            .evaluate(t, &later, limits, Work::Heavy, 0)
            .unwrap();
        assert_eq!(reason.code, "memory_reserve");
        assert_eq!(
            reason.detail,
            "Memory at cgroup ancestor 1: 900.0 MiB available, 1536.0 MiB reserve"
        );
        assert_eq!(
            later.observations(Some(&earlier))["groups"][1]["high_local_delta"],
            3
        );
        assert_eq!(
            later.observations(Some(&earlier))["groups"][1]["high_hierarchical_delta"],
            10
        );
        assert_eq!(
            later
                .reason(limits, Work::Light, STARTUP_RESERVE_KIB)
                .unwrap()
                .code,
            "memory_hard_limit"
        );

        // Host memory and the other healthy observations remain usable with malformed telemetry.
        write("app/command.scope/memory.max", "corrupt\n");
        write(
            "app/command.scope/memory.pressure",
            "full avg10=NaN\nsome avg10=invalid\n",
        );
        let malformed = command_sample(root, &observed, "MemAvailable: NaN kB\n", "");
        assert_eq!(malformed.host_headroom, None);
        assert_eq!(malformed.groups[0].limit, HardLimit::Malformed);
        assert_eq!(malformed.groups[0].pressure, [None, None]);
        assert_eq!(
            malformed.reason(limits, Work::Heavy, 0).unwrap().code,
            "memory_reserve"
        );

        put_bytes("app/memory.current", 2000);
        let healthy = command_sample(root, &observed, host, psi);
        assert!(recovery
            .evaluate(t + SAMPLE_CYCLE, &healthy, limits, Work::Heavy, 0)
            .is_none());
        write("app/command.scope/memory.pressure", "full avg10=7.00\n");
        let stalled = command_sample(root, &observed, host, psi);
        assert_eq!(
            stalled.reason(limits, Work::Heavy, 0).unwrap().detail,
            "Memory PSI at destination cgroup: full 7.00% ≥ 5%"
        );
        assert!(stalled.reason(limits, Work::Light, 0).is_none());
        let undersized = Destination {
            configured_max: Some(mib(900)),
            ..planned
        };
        assert_eq!(
            command_sample(root, &undersized, host, psi)
                .reason(limits, Work::Heavy, 0)
                .unwrap()
                .detail,
            "Memory at configured command scope: 900.0 MiB available, 1536.0 MiB reserve"
        );

        put_bytes("app/memory.max", 65536);
        put_bytes("app/memory.current", 63500);
        write("app/command.scope/memory.pressure", psi);
        assert_eq!(
            command_sample(root, &observed, host, psi)
                .reason(limits, Work::Heavy, 0)
                .unwrap()
                .code,
            "memory_hard_limit"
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
        let held = bind_slot(
            &format!("{shared}.unit.{}", std::process::id()),
            "command.0",
        )
        .unwrap()
        .unwrap();
        let name = format!("{private}.unit.{}", std::process::id());
        let own = bind_slot(&name, "command.0").unwrap();
        assert!(
            own.is_some(),
            "the private namespace must not see the shared holder"
        );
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
        let search = Work::command(&[
            "rg".into(),
            "-n".into(),
            "fixture".into(),
            "build.sh".into(),
        ]);
        assert!(search == Work::Light);
        assert!(try_admit(sample, limits, search, &namespace)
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
        // A shell that names no build tool is not a build.
        assert!(
            Work::command(&["sh".into(), "-c".into(), "sleep 1; printf ok".into()])
                == Work::Standard
        );
    }

    fn work(command: &str) -> Work {
        Work::command(
            &command
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn only_builds_compilers_and_test_suites_are_heavy() {
        for light in [
            "rg -n x src",
            "grep -q x file",
            "test -s episodes/readiness.json",
            "[ -f x ]",
            "git status --short",
            "git -C /repo diff --check",
            "git log -1",
            "git rev-parse HEAD",
            "/usr/bin/sha256sum a b",
            "npm --version",
            "npm ls --depth=0",
            "env FOO=1 grep x y",
            "timeout 30 rg x",
            "time ls",
        ] {
            assert_eq!(work(light), Work::Light, "{light}");
        }
        for heavy in [
            "cargo test -p workspace-service",
            "/home/u/.cargo/bin/cargo build --release",
            "rustc main.rs",
            "npm run verify",
            "npm test",
            "pnpm install",
            "npx vitest run",
            "make -j4",
            "pytest -q",
            "python3 -m pytest tests",
            "docker build .",
            "git clone https://example.test/r.git",
            "env RUST_LOG=1 cargo test",
            "timeout 600 cargo test --locked",
            "nice -n 15 cargo build",
            "blender -b scene.blend",
        ] {
            assert_eq!(work(heavy), Work::Heavy, "{heavy}");
        }
        for standard in [
            "python3 -I scripts/check_registry.py docs/x.md",
            "python3 -B -m unittest discover",
            "node scripts/writing-check.mjs check episodes",
            "node --check a.mjs",
            "bash dist/gate/verify.sh --baseline",
            "git commit -m x",
            "ffmpeg -i a b",
            "some-unknown-tool",
            "",
        ] {
            assert_eq!(work(standard), Work::Standard, "{standard}");
        }
        assert_eq!(
            Work::command(&["bash".into(), "-c".into(), "cd x && npm run build".into()]),
            Work::Heavy
        );
        assert_eq!(
            Work::command(&[
                "bash".into(),
                "-lc".into(),
                "umask 022; timeout 60 ~/.cargo/bin/cargo test".into()
            ]),
            Work::Heavy
        );
        assert_eq!(
            Work::command(&["bash".into(), "-c".into(), "cd x && node a.mjs".into()]),
            Work::Standard
        );
    }

    /// Test processes never admit or hold work on how busy the machine running them is.
    #[test]
    fn test_processes_read_one_fixed_quiet_measurement() {
        assert_eq!(
            std::env::var(MEASUREMENTS_ENV).as_deref(),
            Ok(FIXED_MEASUREMENTS)
        );
        assert!(fixed_measurements());
        let host = Host::read();
        assert_eq!(host.memory.available_kib, Some(FIXED_AVAILABLE_KIB));
        assert_eq!(
            (
                host.memory.full_avg10,
                host.memory.some_avg10,
                host.cpu_pressure
            ),
            (Some(0.0), Some(0.0), Some(0.0))
        );
        for work in [Work::Engine, Work::Light, Work::Standard, Work::Heavy] {
            assert_eq!(Limits::host().pressure(host.memory, work), None);
        }
        let destination = Destination {
            group: Some("system.slice/fixture.scope".into()),
            configured_max: Some(4 << 30),
        };
        let sample = CommandSample::read(&destination);
        assert!(sample.groups.is_empty());
        assert_eq!(sample.configured_max, Some(4 << 30));
        assert!(sample
            .reason(Limits::host(), Work::Heavy, STARTUP_RESERVE_KIB)
            .is_none());
        assert!(sample.quiet());
    }

    #[test]
    fn standard_and_light_commands_never_wait_for_a_full_set_of_heavy_slots() {
        let limits = Limits {
            critical_kib: 512 * 1024,
            heavy_kib: 1536 * 1024,
            slots: Some(1),
            auto_max: DEFAULT_AUTO_MAX,
        };
        let namespace = format!("test.standard.{}", std::process::id());
        let quiet = || sample(64, 0.0, 32, Some(0.0));
        // Sibling tests of this process fork commands all the time. A child keeps a copy of
        // every descriptor open at its fork until it execs (CLOEXEC acts only then), so a
        // probe socket this test just closed can stay bound for the moment a loaded host
        // takes to exec. Readings that need the admission lock or count slots are therefore
        // retried until no such stray copy remains; the expected values are unchanged.
        let build = eventually(|| {
            try_admit(quiet, limits, Work::Heavy, &namespace)
                .unwrap()
                .ok()
        })
        .expect("the first heavy command is admitted");
        assert_eq!(
            try_admit(quiet, limits, Work::Heavy, &namespace)
                .unwrap()
                .err(),
            Some("heavy_command_slot")
        );
        for other in [Work::Standard, Work::Light] {
            assert!(try_admit(quiet, limits, other, &namespace).unwrap().is_ok());
        }
        // A standard command keeps the heavy memory floor.
        let low = || sample(1, 0.0, 32, Some(0.0));
        assert_eq!(
            try_admit(low, limits, Work::Standard, &namespace)
                .unwrap()
                .err(),
            Some("memory_headroom")
        );
        assert!(try_admit(low, limits, Work::Light, &namespace)
            .unwrap()
            .is_ok());
        // The refused heavy admission reports the slots in use and offered.
        let reason = eventually(|| {
            let reason = slot_wait("heavy_command_slot", &namespace, limits, false);
            (reason.detail == "1 of 1 heavy command slots in use").then_some(reason)
        })
        .expect("the refused heavy admission reports 1 of 1 slots in use");
        assert_eq!(reason.observations["slots_in_use"], 1);
        // Dropping the permit frees the slot at once.
        drop(build);
        assert!(
            eventually(|| try_admit(quiet, limits, Work::Heavy, &namespace)
                .unwrap()
                .ok())
            .is_some()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_verification_slice_waits_past_thirty_seconds_and_rechecks_cancellation() {
        let limits = Limits {
            critical_kib: 512,
            heavy_kib: 1024,
            slots: Some(1),
            auto_max: DEFAULT_AUTO_MAX,
        };
        let available = std::sync::atomic::AtomicU64::new(100);
        let source = || Host {
            memory: Memory {
                available_kib: Some(available.load(std::sync::atomic::Ordering::SeqCst)),
                ..Memory::default()
            },
            ..Host::default()
        };
        let (stop, cancel) = tokio::sync::watch::channel(false);
        let wait = headroom_wait(limits, source, SAMPLE_CYCLE, &cancel);
        tokio::pin!(wait);
        tokio::select! {
            result = &mut wait => panic!("slice started under pressure: {result:?}"),
            _ = tokio::time::sleep(Duration::from_secs(60)) => {}
        }
        available.store(4096, std::sync::atomic::Ordering::SeqCst);
        let (waited, reason) = wait.await.unwrap().unwrap();
        assert!(waited >= Duration::from_secs(60));
        assert_eq!(reason, "memory_critical");
        assert!(headroom_wait(limits, source, SAMPLE_CYCLE, &cancel)
            .await
            .unwrap()
            .is_none());
        available.store(100, std::sync::atomic::Ordering::SeqCst);
        stop.send_replace(true);
        assert_eq!(
            headroom_wait(limits, source, SAMPLE_CYCLE, &cancel)
                .await
                .unwrap_err()
                .code(),
            "stop_origin_unknown"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn engine_wait_counts_only_observed_host_pressure() {
        let mut wait = MemoryWait::default();
        for (reason, secs) in [
            ("engine_start_slot", 30),
            ("memory_headroom", 20),
            (CPU_BUSY, 10),
            ("engine_start_slot", 60),
            ("memory_hard_limit", 5),
        ] {
            wait.observe(measured_pressure(reason));
            tokio::time::advance(Duration::from_secs(secs)).await;
        }
        assert_eq!(wait.elapsed(), Duration::from_secs(35));
        wait.observe(false);
        tokio::time::advance(Duration::from_secs(300)).await;
        assert_eq!(wait.elapsed(), Duration::from_secs(35));
    }

    #[test]
    fn only_a_valid_override_sets_engine_start_slots() {
        assert_eq!(ENGINE_START_SLOTS_ENV, "CORTEX_ENGINE_START_SLOTS");
        assert_eq!(engine_start_slots_for(None), None);
        assert_eq!(engine_start_slots_for(Some("3")), Some(3));
        assert_eq!(engine_start_slots_for(Some(" 1 ")), Some(1));
        for invalid in ["0", "5", "two", ""] {
            assert_eq!(engine_start_slots_for(Some(invalid)), None, "{invalid}");
        }
    }

    #[test]
    fn healthy_engines_start_concurrently_and_reserve_projected_memory() {
        let namespace = format!("cortex.test.{}", crate::native_effects::identity().unwrap());
        let limits = Limits {
            critical_kib: 512 * 1024,
            heavy_kib: 1536 * 1024,
            slots: None,
            auto_max: DEFAULT_AUTO_MAX,
        };
        let healthy = || sample(16, 0.0, 8, None);
        let start = || {
            engine_headroom(&namespace, None, healthy, limits)
                .unwrap()
                .unwrap()
        };
        let first = start();
        let second = start();
        let third = start();
        let next = |utilization, memory_margin| {
            engine_headroom(
                &namespace,
                None,
                || {
                    let mut host = healthy();
                    host.cpu_utilization = utilization;
                    host.memory.launch_margin_kib = memory_margin;
                    host
                },
                limits,
            )
            .unwrap()
        };
        assert!(matches!(next(Some(80.0), None), Err(CPU_BUSY)));
        wait_for_socket_release(&namespace, "r3");
        assert!(matches!(
            next(None, Some(4 * STARTUP_RESERVE_KIB)),
            Err("memory_hard_limit")
        ));
        wait_for_socket_release(&namespace, "r3");
        assert!(next(None, Some(4 * STARTUP_RESERVE_KIB + 1)).is_ok());
        drop((first, second, third));
        assert!(next(Some(12.5), None).is_ok());
    }

    #[test]
    fn command_admission_recovers_at_the_first_aggregate_cpu_sample_below_eighty_percent() {
        let namespace = format!("cortex.test.{}", crate::native_effects::identity().unwrap());
        let placement = crate::native_command_scope::Placement::select(false);
        let destination = Destination {
            group: None,
            configured_max: None,
        };
        let mut cycle = SampleCycle::new(destination.clone());
        let limits = Limits {
            critical_kib: 512 * 1024,
            heavy_kib: 1536 * 1024,
            slots: None,
            auto_max: DEFAULT_AUTO_MAX,
        };
        let mut launch = |utilization| {
            try_command_launch(
                &placement,
                limits,
                Work::Light,
                &namespace,
                &mut cycle,
                || {
                    let mut sample = command_sample(
                        Path::new(CGROUP_ROOT),
                        &destination,
                        "MemTotal: 10485760 kB\nMemAvailable: 8192000 kB\n",
                        "",
                    );
                    sample.cpu_utilization = utilization;
                    sample
                },
            )
            .unwrap()
        };
        assert!(launch(None).is_ok());
        let busy = launch(Some(80.0)).err().unwrap();
        assert_eq!(busy.code, CPU_BUSY);
        assert_eq!(busy.observations["host_cpu_utilization_percent"], 80.0);
        assert!(launch(Some(79.9)).is_ok());
    }

    #[tokio::test]
    async fn two_engine_start_slots_admit_two_starts_and_queue_the_third() {
        let namespace = format!("cortex.test.{}", crate::native_effects::identity().unwrap());
        let limits = Limits {
            critical_kib: 512 * 1024,
            heavy_kib: 1536 * 1024,
            slots: None,
            auto_max: DEFAULT_AUTO_MAX,
        };
        let quiet = || sample(16, 0.0, 16, Some(0.0));
        ENGINE_START_SLOTS_FIXTURE
            .scope(2, async {
                let first = try_admit(quiet, limits, Work::Engine, &namespace)
                    .unwrap()
                    .unwrap();
                let second = try_admit(quiet, limits, Work::Engine, &namespace)
                    .unwrap()
                    .unwrap();
                assert!(matches!(
                    try_admit(quiet, limits, Work::Engine, &namespace).unwrap(),
                    Err("engine_start_slot")
                ));
                // A finished handshake frees its slot for the next start.
                drop(first);
                let third = try_admit(quiet, limits, Work::Engine, &namespace)
                    .unwrap()
                    .unwrap();
                drop((second, third));
            })
            .await;
        // An explicitly configured slot keeps starts serialized.
        ENGINE_START_SLOTS_FIXTURE
            .scope(1, async {
                let held = try_admit(quiet, limits, Work::Engine, &namespace)
                    .unwrap()
                    .unwrap();
                assert!(matches!(
                    try_admit(quiet, limits, Work::Engine, &namespace).unwrap(),
                    Err("engine_start_slot")
                ));
                drop(held);
            })
            .await;
    }

    /// Owner stores 2026-12-10/11: 28 commands were refused after a 30-second admission
    /// wait and their workers failed. Active admission has a 20-minute budget.
    #[test]
    fn active_command_admission_budget_is_twenty_minutes() {
        assert_eq!(COMMAND_ADMISSION_BOUND, Duration::from_secs(1200));
    }
}
