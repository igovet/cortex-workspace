//! `test-fast`: the bounded, no-paid default suite.
//!
//! Every step is one bounded subprocess under GNU `timeout --kill-after=5 <seconds>`;
//! steps run one at a time, never in parallel, in the same checkout. No step reaches
//! a paid engine or the network: cargo runs `--locked --offline`, and the account
//! roots (`HOME`, `XDG_*`) point to a fresh scratch directory outside Git (the caller's
//! temp directory, or the user's cache when that is inside a checkout). Cargo and
//! rustup keep their real homes (`CARGO_HOME`, `RUSTUP_HOME`) so the pinned toolchain
//! stays usable. A missing prerequisite (cargo, npm, installed `node_modules`, GNU
//! `timeout`) is an explicit failure (exit 2), never a silent skip.

use crate::json::Res;
use crate::proc::{which, TempDir};
use std::collections::BTreeMap;

#[path = "testrun_affected.rs"]
mod affected;
#[path = "testrun_rust.rs"]
mod rust;
use std::fs;
use std::io::{self, BufRead, BufReader, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Per-test deadline for the Vitest suites, in milliseconds.
const TEST_MS: &str = "60000";
const BUILD_SECONDS: u64 = 900;
/// The `cargo` step runs every headless crate's unit and integration tests one binary after
/// another: about 790 s on an idle 20-core host with a warm build, plus the incremental
/// compile of the changed crates and the slowdown of a loaded machine. 900 s left no
/// headroom (a run was stopped inside the last binaries). The runtime's final verifier
/// allows 20 minutes (1200 s) of child execution per command, so the step keeps 60 s of
/// that for the runner's own startup and teardown.
const CARGO_SECONDS: u64 = 1140;
const NPM_SECONDS: u64 = 600;
/// Enables the test-only peer registry of the worker-question restart journeys, so their
/// recovery fence takes its candidates from the real peers each journey itself registered
/// and no unrelated process of this user can decide a mandatory result.
const RESTART_CENSUS_FEATURE: &str = "workspace-service/restart-census";
/// Set for the `cargo` step: a build of the service tests without the registry then fails
/// the full `native_desktop` run instead of reporting the restart journeys as not run.
const REQUIRE_RESTART_JOURNEYS: &str = "CORTEX_REQUIRE_RESTART_JOURNEYS";
const LIFECYCLE_CARGO_PASSES: &str = "CORTEX_LIFECYCLE_CARGO_PASSES";
/// The `build` step preserves the service it produced under the Cargo target directory and
/// records its SHA-256 there, so the later `ui` step starts exactly those bytes even when
/// another development build replaces the mutable `target/debug/workspace-service`.
const SERVICE_COPY_DIR: &str = ".cortex-test-service";
const SERVICE_NAME: &str = "workspace-service";
const SERVICE_RECORD: &str = ".cortex-test-service.sha256";

/// Whether a step runs the restart journeys and so must not skip them.
fn requires_restart_journeys(step: &str) -> bool {
    step == "cargo"
}

/// Whether a step must emit and retain the positive execution witnesses.
///
/// The documented `CORTEX_REQUIRE_NAMESPACE_FIXTURES` guard is what turns the namespace
/// journeys from a skip into a hard assertion; under it the unfiltered `cargo` stage must
/// also show the witness lines themselves, so a bounded aggregate cannot stand in for them.
fn requires_positive_witnesses(step: &str, namespace_required: bool) -> bool {
    step == "cargo" && namespace_required
}

/// Headless crates; the Tauri crates need GTK and run in the `desktop` step.
const CARGO_PACKAGES: [&str; 6] = [
    "workspace-protocol",
    "cortex-core",
    "cortex-engine",
    "workspace-service",
    "cortex-owner-tools",
    "cortex-xtask",
];

struct Step {
    name: String,
    dir: &'static str,
    argv: Vec<String>,
    seconds: u64,
    /// `node_modules` must exist below `dir` (an npm step).
    needs_modules: bool,
}

/// Emit a bounded, machine-readable record for the owner verifier.
fn report_failure(index: usize, stage: &str, code: i32) {
    let stage = if !stage.is_empty()
        && stage.len() <= 80
        && stage
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        stage
    } else {
        "[unlabelled]"
    };
    eprintln!("\ntest-fast: step={} stage={stage} exit={code}", index + 1);
}

/// Wall-clock milestones of a Vitest step, derived only from the lines it prints.
///
/// The default reporter prints one `RUN` banner before the per-file workers start
/// and one line per completed test file. An outer `timeout` kill therefore leaves a
/// known phase: no banner, a banner without a completed file (the worker spawn and
/// import window), files still completing, or the final summary. Only the child's own
/// output is observed; no command, environment or deadline changes.
#[derive(Clone)]
struct PhaseTrace {
    started: Instant,
    banner_at: Option<Instant>,
    files: usize,
    summary_at: Option<Instant>,
    last_output_at: Option<Instant>,
}

impl Default for PhaseTrace {
    fn default() -> Self {
        Self {
            started: Instant::now(),
            banner_at: None,
            files: 0,
            summary_at: None,
            last_output_at: None,
        }
    }
}

impl PhaseTrace {
    fn observe(&mut self, line: &str) {
        static ANSI: OnceLock<regex::Regex> = OnceLock::new();
        let plain;
        let line = if line.contains('\x1b') {
            plain = ANSI
                .get_or_init(|| regex::Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]").unwrap())
                .replace_all(line, "");
            plain.as_ref()
        } else {
            line
        };
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        let now = Instant::now();
        self.last_output_at = Some(now);
        if self.banner_at.is_none() && line.starts_with("RUN ") && line.contains(" v") {
            self.banner_at = Some(now);
        }
        if is_test_file_result(line) {
            self.files += 1;
        }
        if line.starts_with("Test Files ") || line.starts_with("Tests ") {
            self.summary_at = Some(now);
        }
    }

    fn phase(&self) -> &'static str {
        if self.summary_at.is_some() {
            "summary"
        } else if self.files > 0 {
            "tests"
        } else if self.banner_at.is_some() {
            "before-first-test-file"
        } else {
            "startup"
        }
    }

    /// The facts a killed step appends to its bounded `Step N: exit=` record.
    fn detail(&self) -> String {
        let silent = self.last_output_at.unwrap_or(self.started).elapsed();
        format!(
            "phase={} banner={} files_completed={} silent_s={:.1}",
            self.phase(),
            self.banner_at.is_some(),
            self.files,
            silent.as_secs_f64()
        )
    }
}

/// Whether a default-reporter line names one completed test file.
///
/// Vitest marks a finished file with a status glyph and then its path; a pass, an
/// assertion failure and a skip all end that file's import and test phase.
fn is_test_file_result(line: &str) -> bool {
    const MARKS: [&str; 6] = ["✓", "×", "✗", "↓", "❯", "✔"];
    let Some(rest) = MARKS.iter().find_map(|mark| line.strip_prefix(mark)) else {
        return false;
    };
    let Some(path) = rest.split_whitespace().next() else {
        return false;
    };
    [".ts", ".tsx", ".js", ".jsx", ".mts", ".cts", ".mjs", ".cjs"]
        .iter()
        .any(|extension| path.ends_with(extension))
}

fn cargo_step(name: &str, packages: &[&str], extra: &[&str]) -> Step {
    let mut argv = vec![
        "cargo".to_string(),
        "test".into(),
        "--locked".into(),
        "--offline".into(),
    ];
    for package in packages {
        argv.extend(["-p".to_string(), (*package).to_string()]);
    }
    argv.extend(extra.iter().map(|s| (*s).to_string()));
    Step {
        name: name.into(),
        dir: ".",
        argv,
        seconds: CARGO_SECONDS,
        needs_modules: false,
    }
}

fn npm_step(name: &str, dir: &'static str, script: &str, seconds: u64) -> Step {
    let argv = ["npm", "--prefix", ".", "run", script, "--silent"]
        .map(String::from)
        .to_vec();
    Step {
        name: name.into(),
        dir,
        argv,
        seconds,
        needs_modules: true,
    }
}

/// Vitest's default pool starts one worker per available CPU minus one. The UI suite
/// has one file per worker (245 files now), so on a 16-CPU host that is 15 concurrent
/// forks, a measured 5.3 GB peak and about 640 CPU-seconds for the stage. A verifier
/// command can be granted as little as a tenth of RAM when another command holds the
/// aggregate budget (3.3 GB here), and the verifier's CPU weight gives it only a
/// fraction of the host under load, so the 600 s stage bound is reachable. Capping the
/// pool at four concurrent workers kept every file and test, measured a 2.45 GB peak
/// and about 500 CPU-seconds, and still finished the same suite well inside the bound.
fn vitest_max_workers(parallelism: usize) -> usize {
    parallelism.saturating_sub(1).clamp(1, 4)
}

/// The cap applies only to the UI stage. An explicit nonempty caller value wins; an
/// empty value is treated as unset (Vitest 5.1.0's own truthiness check does the same),
/// and an unknown CPU count leaves Vitest's own default in place. The runner's own
/// value is always at least one.
fn ui_worker_cap(
    step: &str,
    caller: Option<&std::ffi::OsStr>,
    parallelism: Option<usize>,
) -> Option<usize> {
    if step != "ui" || caller.is_some_and(|value| !value.is_empty()) {
        return None;
    }
    parallelism.map(vitest_max_workers)
}

fn steps(_root: &Path) -> Res<Vec<Step>> {
    let mut steps = vec![
        Step {
            name: "build".into(),
            dir: ".",
            argv: [
                "cargo",
                "build",
                "--locked",
                "--offline",
                "-p",
                "cortex-owner-tools",
                "-p",
                "workspace-service",
            ]
            .map(String::from)
            .to_vec(),
            seconds: BUILD_SECONDS,
            needs_modules: false,
        },
        // The restart journeys of `workspace-service` give the service a peer registry
        // (see `RESTART_CENSUS_FEATURE`); no shipped build enables that feature.
        cargo_step(
            "cargo",
            &CARGO_PACKAGES,
            &["--features", RESTART_CENSUS_FEATURE],
        ),
        cargo_step(
            "desktop",
            &["cortex-workspace-desktop"],
            &["--no-default-features"],
        ),
        // Remote access and the phone shell's native side: loopback only, no relay and no web view.
        cargo_step(
            "remote",
            &[
                "workspace-remote",
                "workspace-client",
                "cortex-workspace-android",
            ],
            &[],
        ),
    ];
    steps.push(npm_step("ui", "packages/workspace-ui", "test", NPM_SECONDS));
    let mut ui = steps.pop().unwrap();
    // Vitest has no per-test default deadline; pass one explicitly.
    ui.argv = [
        "npx",
        "--no-install",
        "vitest",
        "run",
        &format!("--testTimeout={TEST_MS}"),
    ]
    .map(String::from)
    .to_vec();
    steps.push(ui);
    let mut desktop_ui = npm_step(
        "desktop-ui",
        "apps/cortex-workspace-desktop",
        "test",
        NPM_SECONDS,
    );
    desktop_ui.argv = [
        "npx",
        "--no-install",
        "vitest",
        "run",
        &format!("--testTimeout={TEST_MS}"),
    ]
    .map(String::from)
    .to_vec();
    steps.push(desktop_ui);
    let mut phone_ui = npm_step(
        "phone-ui",
        "apps/cortex-workspace-android",
        "test",
        NPM_SECONDS,
    );
    phone_ui.argv = [
        "npx",
        "--no-install",
        "vitest",
        "run",
        &format!("--testTimeout={TEST_MS}"),
    ]
    .map(String::from)
    .to_vec();
    steps.push(phone_ui);
    steps.push(Step {
        name: "lifecycle".into(),
        dir: ".",
        argv: vec!["bash".into(), "scripts/check-lifecycle-release.sh".into()],
        seconds: CARGO_SECONDS,
        needs_modules: false,
    });
    // `npm run X --prefix .` keeps each step bound to its own directory.
    Ok(steps)
}

pub struct Options {
    pub list: bool,
    pub affected: Option<String>,
    pub only: Vec<String>,
    pub skip: Vec<String>,
}

impl Options {
    pub fn parse(raw: &[String]) -> Res<Options> {
        let mut options = Options {
            list: false,
            affected: None,
            only: Vec::new(),
            skip: Vec::new(),
        };
        let mut iter = raw.iter();
        while let Some(arg) = iter.next() {
            match arg.as_str() {
                "--list" => options.list = true,
                "--affected" => {
                    let base = iter.next().filter(|base| !base.is_empty() && !base.starts_with('-'))
                        .ok_or("--affected needs a Git base revision")?;
                    if options.affected.replace(base.clone()).is_some() {
                        return Err("--affected may be specified only once".into());
                    }
                }
                "--only" | "--skip" => {
                    let value = iter
                        .next()
                        .ok_or(format!("{arg} needs a comma-separated list of step names"))?;
                    let names: Vec<String> = value
                        .split(',')
                        .filter(|n| !n.is_empty())
                        .map(String::from)
                        .collect();
                    // An empty list must never widen to "every step" (or skip nothing).
                    if names.is_empty() {
                        return Err(format!(
                            "{arg} needs at least one step name; run `test-fast --list`"
                        ));
                    }
                    if arg == "--only" {
                        options.only.extend(names);
                    } else {
                        options.skip.extend(names);
                    }
                }
                other => {
                    return Err(format!(
                        "unknown option {other}; use --list, --only NAMES, --skip NAMES or --affected BASE"
                    ))
                }
            }
        }
        if options.affected.is_some() && (!options.only.is_empty() || !options.skip.is_empty()) {
            return Err("--affected cannot be combined with --only or --skip".into());
        }
        Ok(options)
    }
}

fn account_environment(scratch: &Path) -> Res<BTreeMap<String, String>> {
    let mut env = BTreeMap::new();
    // Keep the real toolchain homes before the account roots move.
    let home = std::env::var("HOME").map_err(|_| "HOME is not set")?;
    env.insert(
        "CARGO_HOME".into(),
        std::env::var("CARGO_HOME").unwrap_or_else(|_| format!("{home}/.cargo")),
    );
    env.insert(
        "RUSTUP_HOME".into(),
        std::env::var("RUSTUP_HOME").unwrap_or_else(|_| format!("{home}/.rustup")),
    );
    for (key, name) in [
        ("HOME", "home"),
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_STATE_HOME", "state"),
        ("XDG_CACHE_HOME", "cache"),
    ] {
        let path = scratch.join(name);
        fs::create_dir(&path).map_err(|e| e.to_string())?;
        crate::proc::chmod(&path, 0o700)?;
        env.insert(key.into(), path.display().to_string());
    }
    Ok(env)
}

/// Resolve once against the invoking PATH, before changing the test cwd or
/// augmenting the child PATH with Cargo's directory. Some distributions ship
/// GNU coreutils under the prefixed name and a different implementation as timeout.
fn gnu_timeout(candidates: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    gnu_timeout_with(candidates, version_probe)
}

/// Selection decision, independent of process spawning: the first candidate
/// whose probe succeeds with GNU `--version` output wins; probe errors reject
/// that candidate.
fn gnu_timeout_with(
    candidates: impl IntoIterator<Item = PathBuf>,
    mut probe: impl FnMut(&Path) -> std::io::Result<(bool, Vec<u8>)>,
) -> Option<PathBuf> {
    candidates
        .into_iter()
        .find(|path| probe(path).is_ok_and(|(success, stdout)| is_gnu_version(success, &stdout)))
}

fn is_gnu_version(success: bool, stdout: &[u8]) -> bool {
    success && stdout.starts_with(b"timeout (GNU coreutils) ")
}

/// Run `<path> --version` and return its exit success and standard output.
fn version_probe(path: &Path) -> std::io::Result<(bool, Vec<u8>)> {
    let out = Command::new(path).arg("--version").output()?;
    Ok((out.status.success(), out.stdout))
}

fn find_gnu_timeout(cwd: &Path) -> Option<PathBuf> {
    gnu_timeout(
        ["timeout", "gnutimeout"]
            .into_iter()
            .filter_map(which)
            .map(|path| cwd.join(path)),
    )
}

fn spawn_reader(
    pipe: impl io::Read + Send + 'static,
    stderr: bool,
    trace: Arc<Mutex<PhaseTrace>>,
    done: mpsc::Sender<()>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(pipe);
        let mut line = Vec::new();
        loop {
            line.clear();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) => break,
                Ok(_) => {
                    if let Ok(mut trace) = trace.lock() {
                        trace.observe(&String::from_utf8_lossy(&line));
                    }
                    let forwarded = if stderr {
                        let mut output = io::stderr().lock();
                        output.write_all(&line).and_then(|()| output.flush())
                    } else {
                        let mut output = io::stdout().lock();
                        output.write_all(&line).and_then(|()| output.flush())
                    };
                    if forwarded.is_err() {
                        break;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let _ = done.send(());
    })
}

/// Run one Vitest step with its output forwarded line by line, so an outer `timeout`
/// kill can be reported against the phase it ended.
///
/// The direct child is waited for exactly as `status()` would. A descendant can still
/// hold a pipe after it exits, so the readers get a bounded drain window and are then
/// detached instead of waiting for EOF.
fn run_traced(command: &mut Command) -> io::Result<(ExitStatus, PhaseTrace)> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let trace = Arc::new(Mutex::new(PhaseTrace::default()));
    let (done, finished) = mpsc::channel();
    let mut readers = Vec::new();
    if let Some(pipe) = child.stdout.take() {
        readers.push(spawn_reader(pipe, false, Arc::clone(&trace), done.clone()));
    }
    if let Some(pipe) = child.stderr.take() {
        readers.push(spawn_reader(pipe, true, Arc::clone(&trace), done.clone()));
    }
    drop(done);
    let status = child.wait();
    for _ in 0..readers.len() {
        let _ = finished.recv_timeout(Duration::from_millis(500));
    }
    // Dropping a still-blocked handle detaches its thread; it cannot outlive this process.
    drop(readers);
    let trace = trace.lock().map(|trace| trace.clone()).unwrap_or_default();
    status.map(|status| (status, trace))
}

/// Preserve the service the `build` step just produced and record its digest.
///
/// Keeping a copy under the Cargo target directory lets the `ui` step start the
/// exact bytes this step built, even if a separate development build overwrites
/// `target/debug/workspace-service`.
fn preserve_built_service(target: &Path) -> Res<()> {
    let built = target.join("debug").join(SERVICE_NAME);
    if !built.is_file() {
        return Err(format!(
            "the build step produced no service binary at {}",
            built.display()
        ));
    }
    let dir = target.join(SERVICE_COPY_DIR);
    fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let preserved = dir.join(SERVICE_NAME);
    fs::copy(&built, &preserved)
        .map_err(|e| format!("cannot preserve {}: {e}", built.display()))?;
    let expected = crate::fsutil::file_digest(&built)?;
    let copied = crate::fsutil::file_digest(&preserved)?;
    if copied != expected {
        return Err(format!(
            "the preserved service {} does not match the built bytes",
            preserved.display()
        ));
    }
    crate::fsutil::write_text(&target.join(SERVICE_RECORD), &format!("{expected}\n"))?;
    println!(
        "test-fast: built service sha256={expected} preserved={}",
        preserved.display()
    );
    Ok(())
}

/// The exact service the `build` step recorded for the `ui` step, when it ran here.
///
/// A missing record is the ordinary standalone case. A present but unreadable, mismatched
/// or incomplete record fails closed: the required gate must never start a silent
/// replacement for the built service.
fn recorded_ui_service(target: &Path) -> Res<Option<(PathBuf, String)>> {
    let record = target.join(SERVICE_RECORD);
    let expected = match fs::read_to_string(&record) {
        Ok(text) => text.trim().to_string(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read {}: {e}", record.display())),
    };
    let valid = expected.len() == 64 && expected.bytes().all(|b| b.is_ascii_hexdigit());
    if !valid {
        return Err(format!(
            "malformed build identity record {}",
            record.display()
        ));
    }
    let preserved = target.join(SERVICE_COPY_DIR).join(SERVICE_NAME);
    if !preserved.is_file() {
        return Err(format!(
            "the recorded build service is missing: {}",
            preserved.display()
        ));
    }
    let actual = crate::fsutil::file_digest(&preserved)?;
    if actual != expected {
        return Err(format!(
            "the preserved service {} changed after the build (expected {expected}, found {actual})",
            preserved.display()
        ));
    }
    Ok(Some((preserved, expected)))
}

pub fn run(root: &Path, options: &Options) -> Res<i32> {
    run_steps(root, options, None)
}

pub fn qualify_snapshot(root: &Path, receipt: &Path) -> Res<()> {
    let options = Options::parse(&["--only".into(), "lifecycle".into()])?;
    if run_steps(root, &options, Some(receipt))? != 0 {
        return Err("lifecycle qualification failed before package build".into());
    }
    Ok(())
}

fn run_steps(root: &Path, options: &Options, receipt: Option<&Path>) -> Res<i32> {
    let mut all = steps(root)?;
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let mut verified_timeout = None;
    if let Some(base) = &options.affected {
        verified_timeout = find_gnu_timeout(&cwd);
        let selection = verified_timeout
            .as_deref()
            .ok_or_else(|| "GNU timeout unavailable for change discovery".to_string())
            .and_then(|timeout| affected::discover(root, timeout, base));
        match selection {
            Ok(selection) => affected::apply(&mut all, &selection),
            Err(reason) => eprintln!(
                "test-fast: affected selection unavailable ({reason}); running full suite"
            ),
        }
    }
    for name in options.only.iter().chain(&options.skip) {
        if !all.iter().any(|s| &s.name == name) {
            return Err(format!("unknown step {name}; run `test-fast --list`"));
        }
    }
    let selected: Vec<&Step> = all
        .iter()
        .filter(|s| {
            (options.only.is_empty() || options.only.contains(&s.name))
                && !options.skip.contains(&s.name)
        })
        .collect();
    // An execution that selects nothing must never read as a pass (for example
    // `--only cargo --skip cargo`); listing alone may show an empty selection.
    if selected.is_empty() && !options.list {
        return Err(
            "the --only/--skip filters select no step; nothing would run (see `test-fast --list`)"
                .into(),
        );
    }
    if options.list {
        for step in &selected {
            println!(
                "{}: (cd {}) {} [{}s]",
                step.name,
                step.dir,
                step.argv.join(" "),
                step.seconds
            );
        }
        return Ok(0);
    }
    let Some(timeout) = verified_timeout.or_else(|| find_gnu_timeout(&cwd)) else {
        eprintln!("Requires GNU timeout (timeout or gnutimeout on PATH).");
        return Ok(2);
    };
    println!("GNU timeout: {}", timeout.display());
    let cargo = which("cargo").or_else(|| {
        let home = std::env::var("CARGO_HOME")
            .ok()
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var("HOME")
                    .ok()
                    .map(|h| PathBuf::from(h).join(".cargo"))
            })?;
        Some(home.join("bin/cargo")).filter(|p| p.is_file())
    });
    for (index, step) in selected.iter().enumerate() {
        if (step.argv[0] == "cargo" || step.name == "lifecycle") && cargo.is_none() {
            eprintln!("Requires cargo for step {}.", step.name);
            report_failure(index, &step.name, 2);
            return Ok(2);
        }
        if step.argv[0] != "cargo" {
            if which(&step.argv[0]).is_none() {
                eprintln!("Requires {} for step {}.", step.argv[0], step.name);
                report_failure(index, &step.name, 2);
                return Ok(2);
            }
            if step.needs_modules && !root.join(step.dir).join("node_modules").is_dir() {
                eprintln!(
                    "Step {} needs installed dependencies: run `npm ci` in {} first.",
                    step.name, step.dir
                );
                report_failure(index, &step.name, 2);
                return Ok(2);
            }
        }
    }
    let scratch = TempDir::new("cortex-fast-")?;
    let account = account_environment(&scratch.0)?;
    // A caller TMPDIR inside a checkout (the runtime's project `.tmp`) would put every
    // child fixture under a Git work tree, which the suites refuse: the children then use a
    // `tmp` directory of the scratch (outside Git, never the system /tmp). A caller TMPDIR
    // outside Git is inherited unchanged.
    let child_tmp = if crate::proc::unsuitable_scratch(&std::env::temp_dir()) {
        let path = scratch.0.join("tmp");
        fs::create_dir(&path).map_err(|e| e.to_string())?;
        crate::proc::chmod(&path, 0o700)?;
        Some(path)
    } else {
        None
    };
    // Match the wrapper's Cargo output location. The read-only verifier
    // supplies an absolute, per-run target directory outside the checkout.
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .filter(|path| !path.is_empty())
        .map(|path| cwd.join(path))
        .unwrap_or_else(|| root.join("target"));
    // The test harness embeds CARGO_BIN_EXE paths. Keep those final outputs
    // under this run so a concurrent build cannot replace a binary on restart.
    let test_target = scratch.0.join("cargo-target");
    let build_dir = std::env::var_os("CARGO_BUILD_BUILD_DIR")
        .filter(|path| !path.is_empty())
        .map(|path| cwd.join(path))
        .unwrap_or_else(|| target.clone());
    let cargo_dir = cargo
        .as_ref()
        .and_then(|c| c.parent().map(Path::to_path_buf));
    let path = std::env::var("PATH").unwrap_or_default();
    let path = match &cargo_dir {
        Some(dir) => format!("{}:{path}", dir.display()),
        None => path,
    };
    // One pool cap for the UI stage: an explicit nonempty caller value (a developer
    // measuring another pool size) keeps its own value; an empty value is unset.
    let parallelism = std::thread::available_parallelism().ok().map(|n| n.get());
    let caller_workers = std::env::var_os("VITEST_MAX_WORKERS");
    let start = Instant::now();
    let mut failed = false;
    let reuse_lifecycle = receipt.is_none()
        && options.only.is_empty()
        && options.skip.is_empty()
        && options.affected.is_none();
    let mut lifecycle_passes = None;
    for (index, step) in selected.iter().enumerate() {
        println!(
            "Step {}: {} ({})",
            index + 1,
            step.name,
            step.argv.join(" ")
        );
        let ui_service = if step.name == "ui" {
            match recorded_ui_service(&target) {
                Ok(binding) => binding,
                Err(reason) => {
                    eprintln!("test-fast: workspace-service identity: {reason}");
                    report_failure(index, &step.name, 1);
                    failed = true;
                    continue;
                }
            }
        } else {
            None
        };
        let is_cargo_test = step.argv.first().is_some_and(|s| s == "cargo")
            && step.argv.get(1).is_some_and(|s| s == "test");
        // The lifecycle script runs only Cargo tests. Keep its featured
        // binaries private as well, including the service used across restarts.
        let private_tests = is_cargo_test || step.name == "lifecycle";
        let step_target = if private_tests { &test_target } else { &target };
        let tick = Instant::now();
        let mut command = Command::new(&timeout);
        command
            .args(["--kill-after=5", &step.seconds.to_string()])
            .args(&step.argv)
            .current_dir(root.join(step.dir));
        command
            .envs(&account)
            .env("PATH", &path)
            .env("CARGO_TARGET_DIR", step_target)
            .env("CORTEX_WORKSPACE_CHANNEL", "dev");
        command.env_remove("CORTEX_LIFECYCLE_EVIDENCE");
        command.env_remove(LIFECYCLE_CARGO_PASSES);
        if step.name == "lifecycle" {
            if let Some(path) = &lifecycle_passes {
                command.env(LIFECYCLE_CARGO_PASSES, path);
            }
        }
        if let Some(receipt) = receipt {
            // A package must not consume binaries or embedded manifest paths
            // from a mutable development checkout, even with a shared cache.
            command
                .env("CORTEX_LIFECYCLE_EVIDENCE", receipt)
                .env("CARGO_BUILD_BUILD_DIR", &test_target);
        } else if private_tests {
            command.env("CARGO_BUILD_BUILD_DIR", &build_dir);
        }
        if let Some(workers) = ui_worker_cap(&step.name, caller_workers.as_deref(), parallelism) {
            command.env("VITEST_MAX_WORKERS", workers.to_string());
        }
        // Sprint scenarios nest deep async calls whose debug frames exceed the 2 MiB test-thread default.
        if std::env::var_os("RUST_MIN_STACK").is_none() {
            command.env("RUST_MIN_STACK", "16777216");
        }
        // Child fixtures use the same caller-selected temporary root as the scratch account.
        if let Some(tmp) = &child_tmp {
            command.env("TMPDIR", tmp);
        }
        command.env_remove("CORTEX_WORKSPACE_RELEASE_AUTHORIZED");
        if requires_restart_journeys(&step.name) {
            command.env(REQUIRE_RESTART_JOURNEYS, "1");
        }
        match step.name.as_str() {
            "cargo" | "desktop" | "remote" | "lifecycle" => {
                command.env(
                    "WORKSPACE_TEST_SERVICE_BINARY",
                    step_target.join("debug").join(SERVICE_NAME),
                );
            }
            "ui" => match &ui_service {
                Some((binary, digest)) => {
                    command.env("WORKSPACE_TEST_SERVICE_BINARY", binary);
                    command.env("WORKSPACE_TEST_SERVICE_SHA256", digest);
                }
                None => {
                    command.env(
                        "WORKSPACE_TEST_SERVICE_BINARY",
                        target.join("debug").join(SERVICE_NAME),
                    );
                }
            },
            _ => {}
        }
        let status = if is_cargo_test {
            rust::run(&mut command).map(|(status, diagnostics)| (status, Some(diagnostics), None))
        } else if step.needs_modules && !io::stdout().is_terminal() {
            // The verifier captures this output: keep the phase an outer kill ends in.
            run_traced(&mut command).map(|(status, trace)| (status, None, Some(trace)))
        } else {
            command.status().map(|status| (status, None, None))
        };
        let (status, diagnostics, trace) =
            status.map_err(|e| format!("cannot start {}: {e}", step.name))?;
        let child_code = status.code().unwrap_or(124);
        let mut code = child_code;
        // Only a successful child stream can carry the witnesses; a failed or truncated
        // stream already fails the stage and must never be read as a pass.
        let witnesses = if child_code == 0
            && requires_positive_witnesses(
                &step.name,
                std::env::var_os("CORTEX_REQUIRE_NAMESPACE_FIXTURES").is_some(),
            ) {
            diagnostics.as_ref().map(|diagnostics| {
                (
                    diagnostics.witnesses.observed(),
                    diagnostics.witnesses.missing(),
                )
            })
        } else {
            None
        };
        if witnesses
            .as_ref()
            .is_some_and(|(_, missing)| !missing.is_empty())
        {
            code = 1;
        }
        if reuse_lifecycle && step.name == "cargo" && code == 0 {
            if let Some(diagnostics) = &diagnostics {
                let path = scratch.0.join("lifecycle-cargo-passes");
                let passes = diagnostics.lifecycle.confirmed().collect::<Vec<_>>().join("\n");
                if fs::write(&path, passes).is_ok() {
                    lifecycle_passes = Some(path);
                }
            }
        }
        // Preserve the build product for UI qualification, separate from the
        // mutable development binary at `target/debug/workspace-service`.
        if child_code == 0 && step.name == "build" {
            if let Err(reason) = preserve_built_service(&target) {
                eprintln!("test-fast: built-service identity: {reason}");
                code = 1;
            }
        }
        // A bounded `Step N: exit=` record already reaches the verifier's failure excerpt,
        // so the phase rides there instead of on a line that excerpt would drop.
        let phase = trace
            .filter(|_| code == 124)
            .map(|trace| format!("; {}", trace.detail()))
            .unwrap_or_default();
        println!(
            "Step {}: exit={code}, {:.2}s{phase}",
            index + 1,
            tick.elapsed().as_secs_f64()
        );
        if let Some((observed, missing)) = &witnesses {
            if missing.is_empty() {
                println!("test-fast: rust-witnesses observed={}", observed.join(","));
            } else {
                eprintln!("test-fast: rust-witnesses missing={}", missing.join(","));
            }
        }
        if code != 0 {
            if let Some(diagnostics) = diagnostics {
                diagnostics.report();
            }
            report_failure(index, &step.name, code);
            failed = true;
        }
    }
    println!(
        "Ran {} steps in {:.2}s",
        selected.len(),
        start.elapsed().as_secs_f64()
    );
    Ok(i32::from(failed))
}

#[cfg(test)]
mod tests {
    use super::*;

    const GNU: &[u8] = b"timeout (GNU coreutils) 9.7\n";

    /// Selects over `names` with scripted probe results; returns the winner and
    /// the exact order in which candidates were probed. Nothing is executed.
    fn select(
        names: &[&str],
        results: &[(&str, std::io::Result<(bool, Vec<u8>)>)],
    ) -> (Option<PathBuf>, Vec<PathBuf>) {
        let mut results: Vec<(PathBuf, std::io::Result<(bool, Vec<u8>)>)> = results
            .iter()
            .map(|(name, r)| {
                let r = match r {
                    Ok(v) => Ok(v.clone()),
                    Err(e) => Err(std::io::Error::from(e.kind())),
                };
                (PathBuf::from(name), r)
            })
            .collect();
        let mut order = Vec::new();
        let chosen = gnu_timeout_with(names.iter().map(PathBuf::from), |path| {
            order.push(path.to_path_buf());
            let at = results
                .iter()
                .position(|(name, _)| name == path)
                .expect("probe result scripted for candidate");
            results.remove(at).1
        });
        (chosen, order)
    }

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn an_empty_step_selection_is_refused_not_widened() {
        let parse =
            |args: &[&str]| Options::parse(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>());
        for args in [
            &["--only", ""][..],
            &["--only", ","],
            &["--skip", ",,"],
            &["--only"],
        ] {
            assert!(parse(args).is_err(), "{args:?} must be refused");
        }
        let only = parse(&["--only", "cargo,"]).unwrap();
        assert_eq!(only.only, ["cargo"]);
    }

    #[test]
    fn opposing_filters_select_no_step_and_never_pass() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let parse =
            |args: &[&str]| Options::parse(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>());
        // Both options name an existing step: the set is empty after filtering.
        let opposing = parse(&["--only", "cargo", "--skip", "cargo"]).unwrap();
        let refused = run(&root, &opposing).unwrap_err();
        assert!(refused.contains("select no step"), "{refused}");
        // Listing keeps its meaning: it prints the (here empty) selection and succeeds.
        let mut listing = parse(&["--only", "cargo", "--skip", "cargo"]).unwrap();
        listing.list = true;
        assert_eq!(run(&root, &listing), Ok(0));
        // An unknown step is still its own refusal.
        let unknown = parse(&["--only", "nope"]).unwrap();
        assert!(run(&root, &unknown)
            .unwrap_err()
            .contains("unknown step nope"));
    }

    #[test]
    fn the_ui_worker_cap_stays_below_the_host_and_at_most_four() {
        assert_eq!(vitest_max_workers(1), 1);
        assert_eq!(vitest_max_workers(2), 1);
        assert_eq!(vitest_max_workers(3), 2);
        assert_eq!(vitest_max_workers(5), 4);
        assert_eq!(vitest_max_workers(16), 4);
        assert_eq!(vitest_max_workers(64), 4);
    }

    #[test]
    fn the_ui_worker_cap_applies_only_to_the_ui_step_and_yields_to_a_nonempty_caller() {
        use std::ffi::OsStr;
        assert_eq!(ui_worker_cap("ui", None, Some(16)), Some(4));
        assert_eq!(ui_worker_cap("ui", Some(OsStr::new("")), Some(16)), Some(4));
        assert_eq!(ui_worker_cap("ui", Some(OsStr::new("8")), Some(16)), None);
        assert_eq!(ui_worker_cap("ui", Some(OsStr::new("0")), Some(16)), None);
        assert_eq!(ui_worker_cap("ui", None, Some(1)), Some(1));
        assert_eq!(ui_worker_cap("ui", None, None), None);
        assert_eq!(ui_worker_cap("desktop-ui", None, Some(16)), None);
        assert_eq!(ui_worker_cap("phone-ui", None, Some(16)), None);
    }

    #[test]
    fn lifecycle_gate_rejects_drift_in_model_config_table_or_pin_set() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/project/spec");
        let scratch = TempDir::new("pin-lifecycle-").unwrap();
        for entry in fs::read_dir(root).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_file() {
                // A frozen release source has 0444 inputs. Only the disposable
                // copy must be writable for the deliberate drift below.
                fs::write(
                    scratch.0.join(entry.file_name()),
                    fs::read(entry.path()).unwrap(),
                )
                .unwrap();
            }
        }
        let matches = || {
            Command::new("bash")
                .current_dir(&scratch.0)
                .args(["check.sh", "--check-pins"])
                .output()
                .unwrap()
                .status
                .success()
        };
        assert!(matches());
        for name in [
            "Lifecycle.tla",
            "ReviewTransition.cfg",
            "ReceiptTransition.tsv",
            "lifecycle.sha256",
        ] {
            let path = scratch.0.join(name);
            let original = fs::read(&path).unwrap();
            fs::write(&path, "drift").unwrap();
            assert!(!matches());
            fs::write(&path, original).unwrap();
        }
    }

    #[test]
    fn lifecycle_gate_rejects_an_empty_cargo_success() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let plan = steps(&root).unwrap();
        let step = plan.iter().find(|step| step.name == "lifecycle").unwrap();
        assert_eq!(step.argv, ["bash", "scripts/check-lifecycle-release.sh"]);
        let scratch = TempDir::new("empty-lifecycle-").unwrap();
        // A renamed filter can exit zero with no matching test. Run only a
        // shell stub here, never a nested Cargo or package build.
        let stub = scratch.0.join("stub.bash");
        fs::write(
            &stub,
            r#"cargo() { printf '%s\n' "$1" > "$HOME/called"; return 0; }"#,
        )
        .unwrap();
        let output = Command::new(&step.argv[0])
            .current_dir(root)
            .env("HOME", &scratch.0)
            .env("CARGO_TARGET_DIR", &scratch.0)
            .env("CARGO_BUILD_BUILD_DIR", &scratch.0)
            .env_remove("CORTEX_LIFECYCLE_EVIDENCE")
            .env("BASH_ENV", stub)
            .args(&step.argv[1..])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert_eq!(
            fs::read_to_string(scratch.0.join("called")).as_deref().ok(),
            Some("test\n"),
            "{stderr}"
        );
        assert!(
            stderr.contains("Missing or duplicate lifecycle result"),
            "{stderr}"
        );
    }

    #[test]
    fn the_cargo_step_enables_the_restart_census_for_the_service_package() {
        // `cargo test --locked --offline -p ... --features workspace-service/restart-census`
        // is what the default runner executes, so the restart executable it selects runs
        // its journeys from the peer registry and never on the shared host table, and the
        // runner requires them: a build without the registry fails instead of skipping.
        assert!(requires_restart_journeys("cargo"));
        assert!(["build", "desktop", "remote", "ui", "desktop-ui"]
            .iter()
            .all(|name| !requires_restart_journeys(name)));
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let steps = steps(&root).unwrap();
        let cargo = steps.iter().find(|s| s.name == "cargo").unwrap();
        assert!(cargo
            .argv
            .windows(2)
            .any(|w| w[0] == "-p" && w[1] == "workspace-service"));
        assert!(cargo
            .argv
            .windows(2)
            .any(|w| w[0] == "--features" && w[1] == RESTART_CENSUS_FEATURE));
        // No other step carries it.
        assert!(steps
            .iter()
            .filter(|s| s.name != "cargo")
            .all(|s| !s.argv.iter().any(|a| a.contains("restart-census"))));
    }

    #[test]
    fn positive_witnesses_are_required_only_for_the_guarded_cargo_step() {
        assert!(requires_positive_witnesses("cargo", true));
        assert!(!requires_positive_witnesses("cargo", false));
        for step in ["build", "desktop", "remote", "ui", "desktop-ui", "phone-ui"] {
            assert!(!requires_positive_witnesses(step, true), "{step}");
        }
    }

    #[test]
    fn the_build_step_preserves_and_records_the_service_for_the_ui_step() {
        let dir = crate::proc::TempDir::new("cw-ui-binding-").unwrap();
        let target = dir.0.join("target");
        let built = target.join("debug").join(SERVICE_NAME);
        std::fs::create_dir_all(built.parent().unwrap()).unwrap();
        std::fs::write(&built, b"first build").unwrap();
        // With no build record the ui step keeps its ordinary standalone fallback.
        assert_eq!(recorded_ui_service(&target).unwrap(), None);
        preserve_built_service(&target).unwrap();
        let (preserved, digest) = recorded_ui_service(&target).unwrap().unwrap();
        assert_eq!(digest, crate::fsutil::sha256_hex(b"first build"));
        assert_eq!(crate::fsutil::file_digest(&preserved).unwrap(), digest);
        // The intervening Cargo stage may rewrite the built path; the preserved copy and
        // the recorded digest stay bound to the original bytes.
        std::fs::write(&built, b"cargo test replacement").unwrap();
        let (preserved, digest) = recorded_ui_service(&target).unwrap().unwrap();
        assert_eq!(digest, crate::fsutil::sha256_hex(b"first build"));
        assert_eq!(
            crate::fsutil::sha256_hex(&std::fs::read(&preserved).unwrap()),
            digest
        );
        // A record whose preserved copy disappeared must fail closed.
        std::fs::remove_file(&preserved).unwrap();
        assert!(recorded_ui_service(&target).is_err());
    }

    #[test]
    fn a_changed_preserved_service_fails_closed() {
        let dir = crate::proc::TempDir::new("cw-ui-changed-").unwrap();
        let target = dir.0.join("target");
        let built = target.join("debug").join(SERVICE_NAME);
        std::fs::create_dir_all(built.parent().unwrap()).unwrap();
        std::fs::write(&built, b"built").unwrap();
        preserve_built_service(&target).unwrap();
        std::fs::write(
            target.join(SERVICE_COPY_DIR).join(SERVICE_NAME),
            b"replaced",
        )
        .unwrap();
        assert!(recorded_ui_service(&target).is_err());
    }

    #[test]
    fn gnu_version_requires_success_and_prefix() {
        assert!(is_gnu_version(true, GNU));
        assert!(!is_gnu_version(false, GNU));
        assert!(!is_gnu_version(
            true,
            b"timeout (uutils coreutils) 0.10.0\n"
        ));
        assert!(!is_gnu_version(true, b" timeout (GNU coreutils) 9.7"));
        assert!(!is_gnu_version(true, b""));
    }

    #[test]
    fn gnu_timeout_prefers_first_verified_candidate_and_stops_probing() {
        let (chosen, order) = select(
            &["timeout", "gnutimeout"],
            &[
                ("timeout", Ok((true, GNU.to_vec()))),
                ("gnutimeout", Ok((true, GNU.to_vec()))),
            ],
        );
        assert_eq!(chosen, Some(PathBuf::from("timeout")));
        assert_eq!(order, paths(&["timeout"]));
    }

    #[test]
    fn gnu_timeout_falls_back_past_non_gnu_failed_and_unspawnable_candidates() {
        let uutils = || Ok((true, b"timeout (uutils coreutils) 0.10.0\n".to_vec()));
        let failed = || Ok((false, GNU.to_vec()));
        let spawn_error = || Err(std::io::Error::from(std::io::ErrorKind::NotFound));
        for (label, first) in [
            ("non-GNU", uutils()),
            ("nonzero exit", failed()),
            ("spawn error", spawn_error()),
        ] {
            let (chosen, order) = select(
                &["timeout", "gnutimeout"],
                &[("timeout", first), ("gnutimeout", Ok((true, GNU.to_vec())))],
            );
            assert_eq!(chosen, Some(PathBuf::from("gnutimeout")), "{label}");
            assert_eq!(order, paths(&["timeout", "gnutimeout"]), "{label}");
        }
    }

    #[test]
    fn gnu_timeout_reports_none_when_no_candidate_is_viable() {
        let (chosen, order) = select(
            &["timeout", "gnutimeout"],
            &[
                ("timeout", Ok((true, b"not timeout\n".to_vec()))),
                (
                    "gnutimeout",
                    Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
                ),
            ],
        );
        assert_eq!(chosen, None);
        assert_eq!(order, paths(&["timeout", "gnutimeout"]));
        assert_eq!(select(&[], &[]), (None, Vec::new()));
    }

    #[test]
    fn version_probe_runs_a_preexisting_executable_and_reports_spawn_errors() {
        // `/bin/sh` is an existing system executable; nothing is written or
        // made executable by this test.
        let (success, stdout) = version_probe(Path::new("/bin/sh")).unwrap_or((false, Vec::new()));
        // `sh --version` support varies; only the contract shape is asserted.
        assert!(!is_gnu_version(success, &stdout));
        let missing = version_probe(Path::new("/nonexistent/cortex-timeout-absent"));
        assert_eq!(missing.unwrap_err().kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn phase_trace_distinguishes_the_pre_test_window_from_running_tests() {
        let mut trace = PhaseTrace::default();
        assert_eq!(trace.phase(), "startup");
        trace.observe("\x1b[1m\x1b[30m\x1b[46m RUN \x1b[49m\x1b[39m\x1b[22m \x1b[36mv5.1.0 \x1b[39m\x1b[90m/checkout/packages/workspace-ui\x1b[39m\n");
        assert_eq!(trace.phase(), "before-first-test-file");
        assert_eq!(trace.files, 0);
        assert!(trace.banner_at.is_some());
        trace.observe(" \x1b[32m✓\x1b[39m test/first-use.test.tsx \x1b[2m(\x1b[22m\x1b[2m14 tests\x1b[22m\x1b[2m)\x1b[22m\x1b[32m 12678\x1b[2mms\x1b[22m\x1b[39m\n");
        assert_eq!(trace.phase(), "tests");
        assert_eq!(trace.files, 1);
        trace.observe(" \x1b[2mTest Files \x1b[22m \x1b[1m\x1b[32m1 passed\x1b[39m\x1b[22m\x1b[90m (1)\x1b[39m\n");
        assert_eq!(trace.phase(), "summary");
    }

    #[test]
    fn a_failed_or_skipped_file_also_ends_the_pre_test_window() {
        let mut trace = PhaseTrace::default();
        trace.observe(" RUN  v5.1.0 /checkout\n");
        trace.observe(" × test/broken.test.ts (2 tests | 1 failed) 30ms\n");
        assert_eq!(trace.phase(), "tests");
        assert_eq!(trace.files, 1);
    }

    #[test]
    fn a_step_killed_before_its_first_file_reports_the_pre_test_phase() {
        // A signalled child is what the runner maps to exit 124, the outer kill's code.
        let mut command = Command::new("/bin/sh");
        command.args([
            "-c",
            "printf ' RUN  v5.1.0 /checkout\\n'; sleep 0.2; kill -9 $$",
        ]);
        let (status, trace) = run_traced(&mut command).unwrap();
        assert_eq!(status.code(), None, "the child must end by signal");
        assert_eq!(trace.phase(), "before-first-test-file");
        assert_eq!(trace.files, 0);
        assert!(trace.banner_at.is_some());
        assert!(trace.detail().contains("files_completed=0"));
    }
}
