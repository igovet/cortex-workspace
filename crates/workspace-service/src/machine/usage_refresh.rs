//! Plan-window and credit refresh for Codex, Claude and OpenKodo: the service's reader of the
//! authenticated account state that settings and route selection rely on.
//!
//! Neither a settings read nor a route selection ever waits for it or reads a
//! provider: they use the cache as it is (`native_routes::credit_renewal`). The
//! service asks for one pass at start and every [`credit_renewal::TICK`] after
//! that, and each settings read and each loaded resolver asks for one as well; a
//! pass runs in the background unless one is already running or one started less
//! than [`credit_renewal::PASS_FLOOR_SECONDS`] ago.
//! Inside a pass each connection is read at most once per five minutes
//! (`usage_refresh::refresh_observed`, failures included), one after another and
//! Codex first, so connections are staggered rather than read at once and one
//! connection's failure never gates another. A pass stops starting reads when it is
//! told to stop (shutdown) or after [`credit_renewal::PASS_BUDGET`]. The reader
//! belongs to the Workspace service ([`service_renewer`]); the standalone ACP stdio
//! agent reads the cache it writes and starts no read. The CLI reads are free and start
//! no model turn: Claude Code's local `/usage` and the Codex app server's
//! `account/rateLimits/read`. Each runs the verified native CLI of the qualified
//! adapter with the user's real `HOME` and the connection's own native directory
//! (`CLAUDE_CONFIG_DIR`/`CODEX_HOME`): the account a session uses, never a copied
//! credential or a login. Nothing is written when no verified CLI exists.
//! OpenKodo uses a separate HTTPS usage read for explicitly configured accounts
//! with its own per-credential cadence, also without a model turn.
use super::openkodo_usage;
use crate::{
    config_read_model::{usage_refresh, ConfigurationReader},
    native_routes::{credit_renewal, RouteEnvironment},
};
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Read, Write},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{atomic::AtomicBool, atomic::Ordering, mpsc, Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

/// One read, including the CLI's exit.
const RUN_BUDGET: Duration = Duration::from_secs(20);
const CLAUDE_ARGS: [&str; 7] = [
    "-p",
    "/usage",
    "--output-format",
    "json",
    "--restricted",
    "--strict-mcp-config",
    "--no-session-persistence",
];

fn now() -> Option<f64> {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs_f64())
}
/// The moment a response is received (the same clock, read again after the read).
fn received() -> Option<f64> {
    now()
}

/// The reader of one state root: the verified native CLIs (found by `locate`) and
/// the account directories its connection registry names.
struct CliReader {
    env: RouteEnvironment,
    locate: credit_renewal::Locate,
    /// An engine whose CLI could not be found, and when: not looked for again for a
    /// minute (finding it verifies the adapter).
    missing: Mutex<std::collections::BTreeMap<&'static str, Instant>>,
}
const ENGINES: [&str; 2] = ["codex-acp", "claude-agent-acp"];
const MISSING_FOR: Duration = Duration::from_secs(60);
impl CliReader {
    /// `(engine, connection id, native account directory)` of every connection that
    /// may be read, Codex first (its credit evidence is what routing waits for).
    fn targets(&self) -> Vec<(&'static str, String, PathBuf)> {
        let Ok(reader) = ConfigurationReader::new(self.env.clone()) else {
            return vec![];
        };
        let mut found = vec![];
        for engine in ENGINES {
            if let Ok(targets) = reader.usage_targets(engine) {
                found.extend(targets.into_iter().map(|(id, dir)| (engine, id, dir)));
            }
        }
        found
    }
    fn openkodo(&self) -> Vec<openkodo_usage::Provider> {
        ConfigurationReader::new(self.env.clone())
            .and_then(|reader| reader.openkodo_targets())
            .unwrap_or_default()
    }
    /// The verified CLI of `engine`, looked for at most once a minute while absent.
    fn cli(&self, engine: &'static str) -> Option<PathBuf> {
        let mut missing = self.missing.lock().unwrap_or_else(|e| e.into_inner());
        if missing
            .get(engine)
            .is_some_and(|at| at.elapsed() < MISSING_FOR)
        {
            return None;
        }
        let found = (self.locate)(engine);
        if found.is_none() {
            missing.insert(engine, Instant::now());
        } else {
            missing.remove(engine);
        }
        found
    }
}
impl credit_renewal::Renewer for CliReader {
    fn connections(&self) -> Vec<String> {
        let mut openkodo = std::collections::BTreeSet::new();
        self.targets()
            .into_iter()
            .map(|(_, id, _)| id)
            .chain(
                self.openkodo()
                    .iter()
                    .filter_map(|p| p.target())
                    .filter_map(|id| openkodo.insert(id.to_owned()).then(|| id.to_owned())),
            )
            .collect()
    }
    fn due(&self, id: &str) -> bool {
        now().is_some_and(|now| {
            if openkodo_usage::is_target(id) {
                openkodo_usage::due(&self.env.state, id, now)
            } else {
                !usage_refresh::checked_recently(&self.env.state, id, now)
            }
        })
    }
    fn read(&self, id: &str, stop: &AtomicBool) {
        if openkodo_usage::is_target(id) {
            // Reload settings immediately before the probe to drop disabled,
            // removed and re-keyed targets from a pass that was already queued.
            if !stop.load(Ordering::SeqCst) {
                if let Some(provider) = self.openkodo().iter().find(|p| p.target() == Some(id)) {
                    openkodo_usage::refresh(&self.env, provider, stop);
                }
            }
            return;
        }
        let env = &self.env;
        let Some(now) = now() else {
            return;
        };
        if stop.load(Ordering::SeqCst) || usage_refresh::checked_recently(&env.state, id, now) {
            return;
        }
        let Some((engine, _, directory)) = self
            .targets()
            .into_iter()
            .find(|(_, target, _)| target == id)
        else {
            return;
        };
        let Some(binary) = self.cli(engine) else {
            return;
        };
        let cwd = env.state.join("cortex/quota/cli-cwd");
        // `now` only schedules the read. Once the connection's lock is held the cadence
        // is judged on a fresh clock (a probe a peer completed while this read looked
        // for its CLI is recent, not a reason to read again), the request starts then,
        // and the response is stamped with the time it is received, after the CLI has
        // answered, because the provider's snapshot is somewhere inside the request.
        // `stop` ends a running child (its whole process group) and reaps it, so the
        // lock is never released while the provider the read started is alive.
        // A connection another process holds is read by that process; nothing is
        // waited for here, and a failed read is checked again after the cadence.
        let _ = usage_refresh::refresh_clocked(
            &env.state,
            id,
            now,
            || received().unwrap_or(now),
            || stop.load(Ordering::SeqCst),
            |started| {
                cortex_core::store::locks::private_directory(&cwd, true).ok()?;
                if engine == "codex-acp" {
                    let response = codex_until(&binary, &env.home, &directory, &cwd, None, stop)?;
                    usage_refresh::parse_codex(&response, started)
                } else {
                    let out = claude_until(&binary, &env.home, &directory, &cwd, None, stop)?;
                    usage_refresh::parse_claude(&out, started)
                }
            },
        );
    }
}
fn reader(
    env: &RouteEnvironment,
    locate: credit_renewal::Locate,
) -> Arc<dyn credit_renewal::Renewer> {
    Arc::new(CliReader {
        env: env.clone(),
        locate,
        missing: Mutex::new(Default::default()),
    })
}
/// The Workspace service's reader: its own configuration finds the native CLIs.
pub(crate) fn service_renewer(
    config: &crate::Config,
    env: &RouteEnvironment,
) -> Arc<dyn credit_renewal::Renewer> {
    let config = config.clone();
    reader(
        env,
        Arc::new(move |engine| super::engine_connection::native_cli(&config, engine)),
    )
}

/// Note a settings read: bind the service's reader for this state root when none is
/// bound yet (the service binds it at start) and start one background pass when one
/// is due. Returns at once.
pub(super) fn ensure(config: &crate::Config, env: &RouteEnvironment) {
    credit_renewal::bind_if_absent(&env.state, || service_renewer(config, env));
    credit_renewal::request(&env.state);
}

/// Cleared environment with only the native account's own variables, an empty
/// private working directory and its own process group.
fn command(
    binary: &Path,
    home: &Path,
    cwd: &Path,
    view: Option<&cortex_engine::filesystem_view::Confinement>,
) -> Option<Command> {
    let path: Vec<_> = std::env::var_os("PATH")
        .map(|p| {
            std::env::split_paths(&p)
                .filter(|p| p.is_absolute())
                .collect()
        })
        .unwrap_or_default();
    let mut command = match view {
        Some(view) => view.command(binary, std::iter::empty::<&str>()),
        None => Command::new(binary),
    };
    command
        .env_clear()
        .envs(view.map(|v| v.environment().clone()).unwrap_or_default())
        .env("HOME", home)
        .env("PATH", std::env::join_paths(path).ok()?)
        .current_dir(cwd)
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .process_group(0);
    for key in ["LANG", "LC_ALL"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    Some(command)
}
/// End the child and anything else in its process group.
fn end(child: &mut Child) {
    unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
    let _ = child.kill();
    let _ = child.wait();
}

/// A stop flag that is never set: the reads that nothing can cancel.
#[cfg(test)]
static NEVER: AtomicBool = AtomicBool::new(false);
/// How often a running read looks at its stop flag.
const STOP_POLL: Duration = Duration::from_millis(50);

/// One bounded `claude -p /usage` run: stdout of a successful exit, else `None`.
#[cfg(test)]
pub(crate) fn claude(
    binary: &Path,
    home: &Path,
    directory: &Path,
    cwd: &Path,
    view: Option<&cortex_engine::filesystem_view::Confinement>,
) -> Option<Vec<u8>> {
    claude_until(binary, home, directory, cwd, view, &NEVER)
}

/// [`claude`] that ends its child and returns `None` as soon as `stop` is set.
pub(crate) fn claude_until(
    binary: &Path,
    home: &Path,
    directory: &Path,
    cwd: &Path,
    view: Option<&cortex_engine::filesystem_view::Confinement>,
    stop: &AtomicBool,
) -> Option<Vec<u8>> {
    if stop.load(Ordering::SeqCst) {
        return None;
    }
    let mut command = command(binary, home, cwd, view)?;
    command
        .args(CLAUDE_ARGS)
        .env("CLAUDE_CONFIG_DIR", directory)
        // Reset times print as UTC, so no time zone table is needed to read them.
        .env("TZ", "UTC")
        .stdin(Stdio::null());
    #[cfg(test)]
    crate::native_account_fixture::on_exec(&mut command, "usage", home).ok()?;
    let deadline = Instant::now() + RUN_BUDGET;
    let mut child = command.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let (sender, received) = mpsc::channel();
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let read = (&mut stdout)
            .take(usage_refresh::MAX_OUTPUT as u64 + 1)
            .read_to_end(&mut out);
        let _ = sender.send(read.ok().map(|_| out));
    });
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline && !stop.load(Ordering::SeqCst) => {
                std::thread::sleep(STOP_POLL)
            }
            _ => break None,
        }
    };
    end(&mut child);
    let left = deadline
        .saturating_duration_since(Instant::now())
        .max(Duration::from_secs(1));
    let out = received.recv_timeout(left).ok().flatten()?;
    (status?.success() && out.len() <= usage_refresh::MAX_OUTPUT).then_some(out)
}

/// One bounded `codex app-server` exchange: `initialize`, then
/// `account/rateLimits/read`. The response to that request, else `None`. The App
/// Server carries the same non-persistent layers as every Cortex-launched one, so
/// the owner's plugin marketplaces are not synced (a `git ls-remote` to each
/// configured remote source) every time the limits are read.
#[cfg(test)]
pub(crate) fn codex(
    binary: &Path,
    home: &Path,
    directory: &Path,
    cwd: &Path,
    view: Option<&cortex_engine::filesystem_view::Confinement>,
) -> Option<Value> {
    codex_until(binary, home, directory, cwd, view, &NEVER)
}

/// [`codex`] that ends its child and returns `None` as soon as `stop` is set.
pub(crate) fn codex_until(
    binary: &Path,
    home: &Path,
    directory: &Path,
    cwd: &Path,
    view: Option<&cortex_engine::filesystem_view::Confinement>,
    stop: &AtomicBool,
) -> Option<Value> {
    codex_exchange_until(command(binary, home, cwd, view)?, home, directory, stop)
}

#[cfg(test)]
fn codex_exchange(command: Command, home: &Path, directory: &Path) -> Option<Value> {
    codex_exchange_until(command, home, directory, &NEVER)
}

fn codex_exchange_until(
    mut command: Command,
    _home: &Path,
    directory: &Path,
    stop: &AtomicBool,
) -> Option<Value> {
    if stop.load(Ordering::SeqCst) {
        return None;
    }
    command
        .args(crate::native_codex_runtime::BASE)
        .arg("app-server")
        .env("CODEX_HOME", directory)
        .stdin(Stdio::piped());
    #[cfg(test)]
    crate::native_account_fixture::on_exec(&mut command, "usage", _home).ok()?;
    let deadline = Instant::now() + RUN_BUDGET;
    let mut child = command.spawn().ok()?;
    let stdout = child.stdout.take()?;
    let (sender, received) = mpsc::channel();
    std::thread::spawn(move || {
        let mut total = 0usize;
        for line in BufReader::new(stdout)
            .take(usage_refresh::MAX_OUTPUT as u64)
            .lines()
        {
            let Ok(line) = line else { break };
            total += line.len();
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if v["id"] == 2 || total > usage_refresh::MAX_OUTPUT {
                let _ = sender.send(v);
                break;
            }
        }
    });
    let requests = [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":"cortex-workspace","version":env!("CARGO_PKG_VERSION")}}}),
        json!({"jsonrpc":"2.0","method":"initialized"}),
        json!({"jsonrpc":"2.0","id":2,"method":"account/rateLimits/read","params":{"excludeResetCreditDetails":true}}),
    ];
    let mut stdin = child.stdin.take()?;
    let written = requests
        .iter()
        .try_for_each(|r| writeln!(stdin, "{r}"))
        .and_then(|_| stdin.flush());
    let response = written.ok().and_then(|_| loop {
        // Wait for the answer in short steps so that `stop` ends the read at once.
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || stop.load(Ordering::SeqCst) {
            break None;
        }
        match received.recv_timeout(left.min(STOP_POLL)) {
            Ok(v) => break Some(v),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break None,
        }
    });
    drop(stdin);
    end(&mut child);
    response.filter(|v| v["id"] == 2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    #[test]
    fn a_pass_runs_only_on_demand_and_never_more_often_than_the_floor() {
        // A connection is read at most every five minutes; passes start at most every 15 seconds.
        assert_eq!(credit_renewal::PASS_FLOOR_SECONDS, 15.0);
        assert_eq!(usage_refresh::REFRESH_AFTER_SECONDS, 300.0);
        // The first request starts one; a request while it runs, or within the floor of its start, does not.
        let floor = credit_renewal::PASS_FLOOR_SECONDS;
        assert!(credit_renewal::pass_due(false, None));
        assert!(!credit_renewal::pass_due(true, None));
        assert!(!credit_renewal::pass_due(true, Some(floor * 10.0)));
        assert!(!credit_renewal::pass_due(false, Some(floor - 0.001)));
        assert!(credit_renewal::pass_due(false, Some(floor)));
    }
    /// Settings read continuously (a window showing the limits), so passes start PASS_FLOOR apart, through the real `refresh` gate: each connection is read
    /// again five minutes and at most one pass (plus the reads before it) after its
    /// last read, never sooner, so what the app shows can stay within about six minutes.
    #[test]
    fn a_connection_is_read_again_within_one_pass_of_five_minutes() {
        let state = std::env::temp_dir().join(format!(
            "cw-usage-cadence-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&state);
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&state)
                .unwrap();
        }
        let state = state.canonicalize().unwrap();
        let ids = ["cn_000000000001", "cn_000000000002"];
        // Each read takes up to 4 s; the next pass starts PASS_FLOOR after one ends.
        let (read, start) = (4.0, 1_800_000_000.0);
        let mut reads: BTreeMap<&str, Vec<f64>> = BTreeMap::new();
        let mut now = start;
        while now < start + 3600.0 {
            for id in ids {
                if usage_refresh::checked_recently(&state, id, now) {
                    continue;
                }
                let at = now;
                let outcome = usage_refresh::refresh(&state, id, at, || {
                    Some(serde_json::Map::from_iter([(
                        "seven_day".to_owned(),
                        json!({"used":1.0,"resets_at":at + 86_400.0}),
                    )]))
                })
                .unwrap();
                assert_eq!(outcome, usage_refresh::Refresh::Checked { ok: true });
                reads.entry(id).or_default().push(at);
                now += read;
            }
            now += credit_renewal::PASS_FLOOR_SECONDS;
        }
        let _ = std::fs::remove_dir_all(&state);
        let worst = credit_renewal::PASS_FLOOR_SECONDS + read * ids.len() as f64;
        for id in ids {
            let times = &reads[id];
            assert!(times.len() >= 11, "{id}: {times:?}");
            for gap in times.windows(2).map(|w| w[1] - w[0]) {
                assert!(
                    gap >= usage_refresh::REFRESH_AFTER_SECONDS,
                    "{id} read early: {gap}"
                );
                assert!(
                    gap <= usage_refresh::REFRESH_AFTER_SECONDS + worst,
                    "{id} read late: {gap}"
                );
            }
        }
        // The app's grace after a due snapshot (USAGE_GRACE_MS, 45 s in port/real.ts) covers that lateness.
        assert!(worst <= 45.0);
    }
    /// Opt-in, free: runs the two reads against the owner's installed CLIs and native
    /// login, writing no Cortex state. `CORTEX_USAGE_LIVE_HOME`, `_CLAUDE` and `_CODEX`
    /// name the real HOME and the two verified executables. Not part of the default suite.
    #[test]
    #[ignore]
    fn live_free_reads_parse_with_the_installed_clis() {
        let var = |k: &str| std::env::var_os(k).map(PathBuf::from);
        let (Some(home), Some(claude_cli), Some(codex_cli)) = (
            var("CORTEX_USAGE_LIVE_HOME"),
            var("CORTEX_USAGE_LIVE_CLAUDE"),
            var("CORTEX_USAGE_LIVE_CODEX"),
        ) else {
            return;
        };
        let cwd = std::env::temp_dir().join(format!("cw-usage-live-{}", std::process::id()));
        std::fs::create_dir(&cwd).unwrap();
        let now = now().unwrap();
        let out =
            claude(&claude_cli, &home, &home.join(".claude"), &cwd, None).expect("claude ran");
        let windows = usage_refresh::parse_claude(&out, now).expect("free local /usage");
        let codex_answer =
            codex(&codex_cli, &home, &home.join(".codex"), &cwd, None).expect("codex answered");
        let codex_windows =
            usage_refresh::parse_codex(&codex_answer, now).expect("documented shape");
        let _ = std::fs::remove_dir_all(&cwd);
        let shape = |w: &usage_refresh::Windows| {
            w.iter()
                .map(|(k, v)| format!("{k}={}%", v["used"]))
                .collect::<Vec<_>>()
                .join(" ")
        };
        println!(
            "claude: {}; codex: {}",
            shape(&windows),
            shape(&codex_windows)
        );
        assert!(windows.contains_key("seven_day"));
    }
    /// The limits read starts the App Server without plugins (whose marketplace sync runs a
    /// `git ls-remote` to every configured remote source) and with the rest of the layers every
    /// Cortex-launched App Server carries. A fake binary records its argv; no engine runs.
    #[test]
    fn the_codex_limits_read_starts_the_app_server_without_plugin_sync() {
        use std::os::unix::fs::DirBuilderExt;
        let root = std::env::temp_dir().join(format!("cw-usage-argv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        let root = root.canonicalize().unwrap();
        let fake = root.join("codex.sh");
        // Interpret the fixture as data: a concurrent fork can inherit an open
        // writer and make direct exec of a freshly written script fail with ETXTBSY.
        // Keep the writer open here so the test exercises that case every time.
        let mut writer = std::fs::File::create(&fake).unwrap();
        writer
            .write_all(
                br#"printf '%s\n' "$@" > argv
while IFS= read -r line; do
    case "$line" in *'"id":2'*) printf '%s\n' '{"id":2,"result":{}}'; exit 0;; esac
done
"#,
            )
            .unwrap();
        let mut command = command(Path::new("/bin/sh"), &root, &root, None).unwrap();
        command.arg(&fake);
        let response = codex_exchange(command, &root, &root).expect("the fake answered");
        drop(writer);
        assert_eq!(response["id"], 2);
        let argv: Vec<String> = std::fs::read_to_string(root.join("argv"))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        let mut expected: Vec<String> = crate::native_codex_runtime::BASE
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        expected.push("app-server".into());
        assert_eq!(argv, expected);
        assert!(argv
            .windows(2)
            .any(|w| w == ["-c", "features.plugins=false"]));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
