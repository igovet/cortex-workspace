//! `AgentRuntime` adapter over `cortex-acp`: launch-command resolution, Codex launcher, session lifecycle.
use crate::runtime::*;
use cortex_acp::{AcpClient, AcpEvent, EngineKind, LaunchSpec, McpServerEntry, SessionConfig, SessionId};
use cortex_domain::{Connections, SettingsRepo};
use serde_json::{json, Value};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

pub const DEFAULT_MANIFEST: &str = "/usr/lib/cortex-workspace-next/engines/engines.json";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchSource {
    Connection,
    Manifest,
    Path,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchResolution {
    pub argv: Vec<String>,
    pub credential_dir: Option<PathBuf>,
    pub source: LaunchSource,
}

/// Engine kind of a route's engine name.
pub fn engine_kind(engine: &str) -> Option<EngineKind> {
    match engine {
        "claude-agent-acp" => Some(EngineKind::ClaudeAgentAcp),
        "codex-acp" => Some(EngineKind::CodexAcp),
        "opencode" => Some(EngineKind::OpenCode),
        _ => None,
    }
}

fn path_default_argv(engine: &str) -> Option<Vec<String>> {
    Some(match engine {
        "claude-agent-acp" => vec!["claude-agent-acp".into()],
        "codex-acp" => vec!["codex-acp".into()],
        "opencode" => vec!["opencode".into(), "acp".into()],
        _ => return None,
    })
}

fn is_exec(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    p.metadata().map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
}

/// Whether `exe` (absolute/relative path or bare name looked up in `path_var`) is an executable file.
pub fn exe_exists(exe: &str, path_var: Option<&OsStr>) -> bool {
    if exe.contains('/') {
        return is_exec(Path::new(exe));
    }
    which(exe, path_var).is_some()
}

pub fn which(exe: &str, path_var: Option<&OsStr>) -> Option<PathBuf> {
    let owned;
    let path = match path_var {
        Some(p) => p,
        None => {
            owned = std::env::var_os("PATH").unwrap_or_default();
            &owned
        }
    };
    std::env::split_paths(path).map(|d| d.join(exe)).find(|p| is_exec(p))
}

/// Connection credential dir (`credential_ref.path`) of the first connection of `engine` that has one.
fn credential_dir(conns: &Connections, engine: &str) -> Option<PathBuf> {
    conns
        .connections
        .values()
        .filter(|c| c.engine == engine)
        .find_map(|c| c.extra.get("credential_ref")?.get("path")?.as_str().filter(|p| !p.is_empty()).map(PathBuf::from))
}

/// Order: first configured connection of the engine with a usable `launch_command`, then the bundled
/// manifest (`{engine: [argv...]}`), then PATH lookup.
pub fn resolve_launch(engine: &str, conns: &Connections, manifest: &Path, path_var: Option<&OsStr>) -> Result<LaunchResolution, RuntimeError> {
    let cred = credential_dir(conns, engine);
    let usable = |argv: &[String]| argv.first().is_some_and(|e| exe_exists(e, path_var));
    if let Some(c) = conns.connections.values().find(|c| c.engine == engine && !c.launch_command.is_empty()) {
        if usable(&c.launch_command) {
            return Ok(LaunchResolution { argv: c.launch_command.clone(), credential_dir: cred, source: LaunchSource::Connection });
        }
    }
    if let Ok(text) = std::fs::read_to_string(manifest) {
        if let Ok(v) = serde_json::from_str::<Value>(&text) {
            let argv: Vec<String> = v[engine].as_array().into_iter().flatten().filter_map(|s| s.as_str().map(String::from)).collect();
            if usable(&argv) {
                return Ok(LaunchResolution { argv, credential_dir: cred, source: LaunchSource::Manifest });
            }
        }
    }
    if let Some(argv) = path_default_argv(engine) {
        if let Some(found) = which(&argv[0], path_var) {
            let mut argv = argv;
            argv[0] = found.to_string_lossy().into_owned();
            return Ok(LaunchResolution { argv, credential_dir: cred, source: LaunchSource::Path });
        }
    }
    Err(RuntimeError::Failed(format!("no launch command for engine `{engine}`: no usable connection, manifest entry or PATH binary")))
}

// ---------------------------------------------------------------- Codex launcher

const CODEX_BASE_LAYERS: &[&str] = &[
    "agents.enabled=false",
    "features.multi_agent=false",
    "features.multi_agent_v2=false",
    "features.plugins=false",
    "features.hooks=false",
    "features.apps=false",
    "features.shell_tool=false",
    "features.view_image=false",
    "tools.experimental_request_user_input.enabled=false",
];

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Contents of the private launcher codex-acp runs as `$CODEX_PATH app-server`.
pub fn codex_launcher_script(real_codex: &Path) -> String {
    let mut s = String::from("#!/bin/sh\nexec ");
    s.push_str(&sh_quote(&real_codex.to_string_lossy()));
    for layer in CODEX_BASE_LAYERS {
        s.push_str(" -c ");
        s.push_str(&sh_quote(layer));
    }
    s.push_str(" \"$@\"\n");
    s
}

/// Writes `<dir>/codex-launcher.sh` with mode 0700.
pub fn write_codex_launcher(dir: &Path, real_codex: &Path) -> std::io::Result<PathBuf> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::create_dir_all(dir)?;
    let path = dir.join("codex-launcher.sh");
    let _ = std::fs::remove_file(&path);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o700).open(&path)?;
    f.write_all(codex_launcher_script(real_codex).as_bytes())?;
    f.sync_all()?;
    Ok(path)
}

/// The real `codex` binary shipped inside the codex-acp install (`node_modules/@openai/codex-*/vendor/*/bin/codex`),
/// found from the launch argv; falls back to `codex` on PATH.
pub fn find_real_codex(argv: &[String], path_var: Option<&OsStr>) -> Option<PathBuf> {
    let from_scope = |scope: &Path| -> Option<PathBuf> {
        let mut dirs: Vec<PathBuf> = std::fs::read_dir(scope).ok()?.filter_map(|e| e.ok()).map(|e| e.path()).collect();
        dirs.sort();
        for d in dirs {
            if !d.file_name()?.to_string_lossy().starts_with("codex-") {
                continue;
            }
            let vendor = d.join("vendor");
            let mut triples: Vec<PathBuf> = std::fs::read_dir(&vendor).ok()?.filter_map(|e| e.ok()).map(|e| e.path()).collect();
            triples.sort();
            for t in triples {
                let bin = t.join("bin").join("codex");
                if is_exec(&bin) {
                    return Some(bin);
                }
            }
        }
        None
    };
    for arg in argv {
        let p = Path::new(arg);
        for a in p.ancestors() {
            if a.file_name().is_some_and(|n| n == "node_modules") {
                if let Some(f) = from_scope(&a.join("@openai")) {
                    return Some(f);
                }
            }
            if let Some(f) = from_scope(&a.join("node_modules").join("@openai")) {
                return Some(f);
            }
        }
    }
    which("codex", path_var)
}

// ---------------------------------------------------------------- runtime

#[derive(Clone)]
pub struct AcpRuntimeConfig {
    /// Per-session working files (instructions, Codex launcher) go to `<sessions_root>/<session_id>/`.
    pub sessions_root: PathBuf,
    /// MCP server command (default: the current executable) and args (`["mcp"]`).
    pub mcp_command: PathBuf,
    pub mcp_args: Vec<String>,
    pub manifest_path: PathBuf,
    /// PATH used for lookups (default: process PATH).
    pub path_var: Option<OsString>,
    /// Extra environment for the engine process (tests: `FAKE_ENGINE_SCRIPT`).
    pub extra_env: Vec<(String, String)>,
    pub request_timeout: Duration,
}

impl AcpRuntimeConfig {
    pub fn new(sessions_root: impl Into<PathBuf>) -> Self {
        Self {
            sessions_root: sessions_root.into(),
            mcp_command: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("cortex")),
            mcp_args: vec!["mcp".into()],
            manifest_path: PathBuf::from(DEFAULT_MANIFEST),
            path_var: None,
            extra_env: vec![],
            request_timeout: Duration::from_secs(120),
        }
    }
}

pub struct AcpRuntime {
    settings: Arc<dyn SettingsRepo + Send + Sync>,
    cfg: AcpRuntimeConfig,
}

impl AcpRuntime {
    pub fn new(settings: Arc<dyn SettingsRepo + Send + Sync>, cfg: AcpRuntimeConfig) -> Self {
        Self { settings, cfg }
    }

    fn rt_err(e: impl std::fmt::Display) -> RuntimeError {
        RuntimeError::Failed(e.to_string())
    }

    /// Opens the session; every failure up to and including `session/new` (+ model/effort selection) means the
    /// route cannot be used, which callers answer with another route.
    async fn open(&self, req: SessionRequest) -> Result<Box<dyn AgentSession>, RuntimeError> {
        let route = req.route.clone();
        let unavailable = |reason: String| RuntimeError::route_unavailable(route.clone(), reason);
        let engine_name = req.route.engine().to_string();
        let kind = engine_kind(&engine_name).ok_or_else(|| unavailable(format!("unsupported engine `{engine_name}`")))?;
        let conns = self.settings.connections().map_err(Self::rt_err)?;
        let launch = resolve_launch(&engine_name, &conns, &self.cfg.manifest_path, self.cfg.path_var.as_deref())
            .map_err(|e| unavailable(e.to_string()))?;
        let safe: String = req.session_id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
        let dir = self.cfg.sessions_root.join(safe);
        std::fs::create_dir_all(&dir).map_err(Self::rt_err)?;

        let mut spec = LaunchSpec::new(kind, launch.argv.clone(), &req.cwd, launch.credential_dir.clone());
        for (k, v) in &self.cfg.extra_env {
            spec = spec.with_env(k, v);
        }
        let mut sc = SessionConfig::new(&req.cwd, &req.system_prompt, &dir);
        sc.mcp_servers.push(McpServerEntry {
            name: "cortex".into(),
            command: self.cfg.mcp_command.to_string_lossy().into_owned(),
            args: self.cfg.mcp_args.clone(),
            env: req.mcp_env.clone(),
        });
        sc.model = Some(req.route.model().to_string());
        if kind == EngineKind::CodexAcp {
            let real = find_real_codex(&launch.argv, self.cfg.path_var.as_deref())
                .ok_or_else(|| unavailable("codex binary not found for the private launcher".into()))?;
            let launcher = write_codex_launcher(&dir, &real).map_err(Self::rt_err)?;
            spec = spec.with_env("CODEX_PATH", &launcher.to_string_lossy());
        }
        spec.apply_session(&sc).map_err(Self::rt_err)?;

        let (mut client, rx) = AcpClient::launch(spec).await.map_err(|e| unavailable(e.to_string()))?;
        client.set_request_timeout(self.cfg.request_timeout);
        let opened = async {
            client.initialize().await?;
            let sid = client.new_session(&sc).await?;
            // An engine that does not advertise an effort option keeps its default; an advertised option
            // that lacks the requested value makes the route unusable.
            if let Err(e) = client.set_config_option(&sid, "effort", req.route.effort().as_str()).await {
                if !matches!(e, cortex_acp::AcpError::Unsupported(_)) {
                    return Err(e);
                }
            }
            Ok(sid)
        }
        .await;
        match opened {
            Ok(sid) => Ok(Box::new(AcpSession { client, rx: Mutex::new(rx), sid })),
            Err(e) => {
                let tail = client.stderr_tail().join(" | ");
                client.shutdown().await;
                Err(unavailable(format!("{e}{}", if tail.is_empty() { String::new() } else { format!(" (engine stderr: {tail})") })))
            }
        }
    }
}

impl AgentRuntime for AcpRuntime {
    fn open_session(&self, req: SessionRequest) -> BoxFuture<'_, Result<Box<dyn AgentSession>, RuntimeError>> {
        Box::pin(self.open(req))
    }
}

struct AcpSession {
    client: AcpClient,
    rx: Mutex<tokio::sync::mpsc::Receiver<AcpEvent>>,
    sid: SessionId,
}

fn event_value(ev: AcpEvent) -> Option<Value> {
    match ev {
        AcpEvent::Update { update, .. } => Some(update),
        AcpEvent::Permission { tool, allowed, .. } => Some(json!({"sessionUpdate":"permission","tool":tool,"allowed":allowed})),
        AcpEvent::Closed { reason } => Some(json!({"sessionUpdate":"closed","reason":reason})),
        AcpEvent::Notice { .. } => None,
    }
}

impl AgentSession for AcpSession {
    fn prompt<'a>(&'a self, text: &'a str, on_event: OnEvent<'a>) -> BoxFuture<'a, Result<StopReason, RuntimeError>> {
        Box::pin(async move {
            let mut rx = self.rx.lock().await;
            let fut = self.client.prompt(&self.sid, text);
            tokio::pin!(fut);
            let result = loop {
                tokio::select! {
                    r = &mut fut => break r,
                    Some(ev) = rx.recv() => if let Some(v) = event_value(ev) { on_event(v) },
                }
            };
            while let Ok(ev) = rx.try_recv() {
                if let Some(v) = event_value(ev) {
                    on_event(v);
                }
            }
            result.map(map_stop).map_err(|e| {
                let tail = self.client.stderr_tail().last().cloned().unwrap_or_default();
                RuntimeError::Failed(if tail.is_empty() { e.to_string() } else { format!("{e} (engine stderr: {tail})") })
            })
        })
    }
    fn cancel(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let _ = self.client.cancel(&self.sid).await;
        })
    }
    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(self.client.shutdown())
    }
}

fn map_stop(r: cortex_acp::StopReason) -> StopReason {
    use cortex_acp::StopReason as S;
    match r {
        S::EndTurn => StopReason::EndTurn,
        S::Cancelled => StopReason::Cancelled,
        S::Refusal => StopReason::Refusal,
        S::MaxTokens => StopReason::MaxTokens,
        S::MaxTurnRequests => StopReason::Other("max_turn_requests".into()),
        S::Other(o) => StopReason::Other(o),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn exe(dir: &Path, rel: &str) -> PathBuf {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }
    fn conns(v: Value) -> Connections {
        serde_json::from_value(json!({"connections": v})).unwrap()
    }
    fn conn(engine: &str, launch: Value, cred: &str) -> Value {
        json!({"engine":engine,"launch_command":launch,"credential_ref":{"kind":"engine_native_dir","path":cred}})
    }

    #[test]
    fn connection_launch_command_wins_when_executable_exists() {
        let d = tempfile::tempdir().unwrap();
        let bin = exe(d.path(), "bin/claude-conn");
        let manifest = d.path().join("m.json");
        std::fs::write(&manifest, json!({"claude-agent-acp":[exe(d.path(),"bin/claude-manifest")]}).to_string()).unwrap();
        let c = conns(json!({"a": conn("claude-agent-acp", json!([bin, "x.js"]), "/cred/a")}));
        let r = resolve_launch("claude-agent-acp", &c, &manifest, Some(OsStr::new(""))).unwrap();
        assert_eq!(r.source, LaunchSource::Connection);
        assert_eq!(r.argv, vec![bin.to_string_lossy().to_string(), "x.js".into()]);
        assert_eq!(r.credential_dir, Some(PathBuf::from("/cred/a")));
    }

    #[test]
    fn first_connection_with_launch_command_is_used() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (exe(d.path(), "a"), exe(d.path(), "b"));
        let c = conns(json!({
            "no_launch": {"engine":"codex-acp","launch_command":[]},
            "a": conn("codex-acp", json!([a]), "/ca"),
            "b": conn("codex-acp", json!([b]), "/cb"),
        }));
        let r = resolve_launch("codex-acp", &c, Path::new("/nope"), Some(OsStr::new(""))).unwrap();
        assert_eq!(r.argv[0], a.to_string_lossy());
        assert_eq!(r.credential_dir, Some(PathBuf::from("/ca")));
    }

    #[test]
    fn missing_connection_executable_falls_back_to_manifest_keeping_credentials() {
        let d = tempfile::tempdir().unwrap();
        let m = exe(d.path(), "bin/from-manifest");
        let manifest = d.path().join("m.json");
        std::fs::write(&manifest, json!({"claude-agent-acp":[m, "arg"]}).to_string()).unwrap();
        let c = conns(json!({"a": conn("claude-agent-acp", json!(["/does/not/exist", "x"]), "/cred")}));
        let r = resolve_launch("claude-agent-acp", &c, &manifest, Some(OsStr::new(""))).unwrap();
        assert_eq!(r.source, LaunchSource::Manifest);
        assert_eq!(r.argv[1], "arg");
        assert_eq!(r.credential_dir, Some(PathBuf::from("/cred")));
    }

    #[test]
    fn falls_back_to_path_lookup_with_default_args() {
        let d = tempfile::tempdir().unwrap();
        let bindir = d.path().join("bin");
        let oc = exe(d.path(), "bin/opencode");
        let path = std::env::join_paths([&bindir]).unwrap();
        let r = resolve_launch("opencode", &Connections::default(), Path::new("/nope"), Some(&path)).unwrap();
        assert_eq!(r.source, LaunchSource::Path);
        assert_eq!(r.argv, vec![oc.to_string_lossy().to_string(), "acp".to_string()]);
        assert_eq!(r.credential_dir, None);
        exe(d.path(), "bin/claude-agent-acp");
        exe(d.path(), "bin/codex-acp");
        assert!(resolve_launch("claude-agent-acp", &Connections::default(), Path::new("/nope"), Some(&path)).is_ok());
        assert!(resolve_launch("codex-acp", &Connections::default(), Path::new("/nope"), Some(&path)).is_ok());
    }

    #[test]
    fn unresolvable_engine_is_an_error() {
        let e = resolve_launch("claude-agent-acp", &Connections::default(), Path::new("/nope"), Some(OsStr::new("/nonexistent"))).unwrap_err();
        assert!(e.to_string().contains("claude-agent-acp"));
        assert!(resolve_launch("mystery", &Connections::default(), Path::new("/nope"), None).is_err());
    }

    #[test]
    fn codex_launcher_script_carries_base_layers_and_forwards_args() {
        let s = codex_launcher_script(Path::new("/opt/it's/codex"));
        assert!(s.starts_with("#!/bin/sh\nexec '/opt/it'\\''s/codex'"));
        for layer in [
            "agents.enabled=false",
            "features.multi_agent=false",
            "features.multi_agent_v2=false",
            "features.plugins=false",
            "features.hooks=false",
            "features.apps=false",
            "features.shell_tool=false",
            "features.view_image=false",
            "tools.experimental_request_user_input.enabled=false",
        ] {
            assert!(s.contains(&format!("-c '{layer}'")), "{layer}");
        }
        assert!(s.trim_end().ends_with("\"$@\""));
    }

    #[test]
    fn codex_launcher_file_is_private_and_runs_the_real_binary() {
        let d = tempfile::tempdir().unwrap();
        let real = d.path().join("real-codex");
        std::fs::write(&real, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();
        let l = write_codex_launcher(&d.path().join("sess"), &real).unwrap();
        assert_eq!(std::fs::metadata(&l).unwrap().permissions().mode() & 0o777, 0o700);
        let out = std::process::Command::new(&l).arg("app-server").output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        assert!(text.contains("features.shell_tool=false") && text.trim_end().ends_with("app-server"), "{text}");
    }

    #[test]
    fn real_codex_is_found_inside_the_acp_install() {
        let d = tempfile::tempdir().unwrap();
        let nm = d.path().join("engines/node_modules");
        let codex = exe(&nm, "@openai/codex-linux-x64/vendor/x86_64-unknown-linux-musl/bin/codex");
        std::fs::create_dir_all(nm.join("@agentclientprotocol/codex-acp/dist")).unwrap();
        let argv = vec!["/usr/bin/node".to_string(), nm.join("@agentclientprotocol/codex-acp/dist/index.js").to_string_lossy().into_owned()];
        assert_eq!(find_real_codex(&argv, Some(OsStr::new(""))), Some(codex));
        assert_eq!(find_real_codex(&["x".into()], Some(OsStr::new(""))), None);
    }

    // ---- characterization tests (coverage audit): launch-command resolution order

    #[test]
    fn characterizes_only_the_first_connection_with_a_launch_command_is_tried() {
        let d = tempfile::tempdir().unwrap();
        let (m, b) = (exe(d.path(), "m"), exe(d.path(), "b"));
        let manifest = d.path().join("m.json");
        std::fs::write(&manifest, json!({"codex-acp":[m]}).to_string()).unwrap();
        let c = conns(json!({
            "a": conn("codex-acp", json!(["/does/not/exist"]), "/ca"),
            "b": conn("codex-acp", json!([b]), "/cb"),
        }));
        let r = resolve_launch("codex-acp", &c, &manifest, Some(OsStr::new(""))).unwrap();
        assert_eq!(r.source, LaunchSource::Manifest, "an unusable first connection falls through to the manifest, not to the next connection");
        assert_eq!(r.credential_dir, Some(PathBuf::from("/ca")), "credentials still come from the first connection with one");
    }

    #[test]
    fn characterizes_connections_of_other_engines_are_ignored() {
        let d = tempfile::tempdir().unwrap();
        let other = exe(d.path(), "other");
        let c = conns(json!({"x": conn("codex-acp", json!([other]), "/c")}));
        let e = resolve_launch("claude-agent-acp", &c, Path::new("/nope"), Some(OsStr::new(""))).unwrap_err();
        assert!(e.to_string().contains("claude-agent-acp"));
    }

    #[test]
    fn characterizes_malformed_or_unusable_manifest_entries_fall_through_to_path() {
        let d = tempfile::tempdir().unwrap();
        let on_path = exe(d.path(), "bin/codex-acp");
        let path = std::env::join_paths([d.path().join("bin")]).unwrap();
        let manifest = d.path().join("m.json");
        for body in ["not json", "{\"codex-acp\":[\"/does/not/exist\"]}", "{\"codex-acp\":[]}", "{\"codex-acp\":\"str\"}"] {
            std::fs::write(&manifest, body).unwrap();
            let r = resolve_launch("codex-acp", &Connections::default(), &manifest, Some(&path)).unwrap();
            assert_eq!((r.source, r.argv), (LaunchSource::Path, vec![on_path.to_string_lossy().to_string()]), "{body}");
        }
    }

    #[test]
    fn characterizes_non_executable_files_are_not_usable_launch_commands() {
        let d = tempfile::tempdir().unwrap();
        let plain = d.path().join("plain");
        std::fs::write(&plain, "x").unwrap();
        assert!(!exe_exists(plain.to_str().unwrap(), None));
        assert!(!exe_exists(d.path().to_str().unwrap(), None), "directories are not executables");
        assert!(exe_exists(exe(d.path(), "run").to_str().unwrap(), None));
        let c = conns(json!({"a": conn("opencode", json!([plain]), "/c")}));
        assert!(resolve_launch("opencode", &c, Path::new("/nope"), Some(OsStr::new(""))).is_err());
    }

    #[test]
    fn characterizes_engine_kind_mapping() {
        assert_eq!(engine_kind("claude-agent-acp"), Some(EngineKind::ClaudeAgentAcp));
        assert_eq!(engine_kind("codex-acp"), Some(EngineKind::CodexAcp));
        assert_eq!(engine_kind("opencode"), Some(EngineKind::OpenCode));
        assert_eq!(engine_kind("claude"), None, "route engines use the full ACP names");
    }

    #[test]
    fn characterizes_stop_reason_mapping() {
        use cortex_acp::StopReason as S;
        assert_eq!(map_stop(S::EndTurn), StopReason::EndTurn);
        assert_eq!(map_stop(S::Cancelled), StopReason::Cancelled);
        assert_eq!(map_stop(S::Refusal), StopReason::Refusal);
        assert_eq!(map_stop(S::MaxTokens), StopReason::MaxTokens);
        assert_eq!(map_stop(S::MaxTurnRequests), StopReason::Other("max_turn_requests".into()));
        assert_eq!(map_stop(S::Other("x".into())), StopReason::Other("x".into()));
    }

    #[test]
    fn characterizes_events_are_mapped_for_the_transcript() {
        let ev = event_value(AcpEvent::Closed { reason: "bye".into() }).unwrap();
        assert_eq!(ev, json!({"sessionUpdate":"closed","reason":"bye"}));
    }
}
