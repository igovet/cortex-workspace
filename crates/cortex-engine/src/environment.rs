//! Fixed allowlist, explicit native-account HOME, no channel credentials in engine env.
//! Python oracle: src/cortex_runtime/connections/environment.py:1-55,77-103,
//! including its pinned `CODEX_PATH`/`NO_BROWSER` pair (lines 162-230).
//! Install verification, pinned launch wrappers and credential selection are service policy.
use crate::{broker::RelayEntry, Error, Result};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineKind {
    Codex,
    Claude,
    OpenCode,
}
impl EngineKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Codex => "codex-acp",
            Self::Claude => "claude-agent-acp",
            Self::OpenCode => "opencode",
        }
    }
}
/// Codex only: service policy that writes Cortex's private native Codex
/// launcher when the engine actually starts, never while a route is only
/// resolved or presented. `LaunchSpec::launch_environment` exports the
/// returned path as `CODEX_PATH` with `NO_BROWSER=1` and [`CODEX_CONFIG`], so
/// codex-acp runs App Server through it and keeps its session threads' features
/// off; a preparation error refuses the launch.
///
/// A session's MCP relays travel with the launcher, never in ACP `session/new`:
/// codex-acp turns ACP servers into one `mcp_servers` table in each thread's
/// config, and Codex lets that table replace the launcher's own `mcp_servers`
/// layer, which is where the owner's configured servers are turned off. The
/// launcher defines these relays as App Server `-c` layers instead.
#[derive(Clone)]
pub struct CodexLauncher {
    prepare: Arc<dyn Fn() -> Result<PathBuf> + Send + Sync>,
    servers: Vec<RelayEntry>,
}
/// The secret-free relay entries a launcher hands to its App Server
/// (`native_codex_runtime` in the service reads and checks them).
pub const CODEX_MCP_SERVERS: &str = "CORTEX_CODEX_MCP_SERVERS";
/// codex-acp's own session config (a JSON object, read once at startup). codex-acp
/// sends a `features` table in every `thread/start` config; App Server lets that
/// table replace the whole `features` layer of its `-c` flags, so a feature the
/// launcher turns off there (plugins, whose MCP servers then start) is back on for
/// the thread. codex-acp spreads this config's `features` into that table, so the
/// same features stay off for every session thread. Codex itself never reads it.
pub const CODEX_CONFIG: &str = "CODEX_CONFIG";
/// The Codex features every Cortex-launched App Server and session thread runs
/// without: no subagents, plugins, hooks, apps or native shell/image tools.
pub const CODEX_DISABLED_FEATURES: &[&str] = &[
    "multi_agent",
    "multi_agent_v2",
    "plugins",
    "hooks",
    "apps",
    "shell_tool",
    "view_image",
];
/// The `CODEX_CONFIG` value of a launcher-backed Codex launch: exactly
/// [`CODEX_DISABLED_FEATURES`], each `false`.
pub fn codex_thread_config() -> String {
    codex_thread_config_with(None, None)
}

pub(crate) fn codex_thread_config_with(instructions: Option<&Path>, model: Option<&str>) -> String {
    let features: serde_json::Map<String, serde_json::Value> = CODEX_DISABLED_FEATURES
        .iter()
        .map(|name| ((*name).to_owned(), serde_json::Value::Bool(false)))
        .collect();
    let mut config = serde_json::json!({ "features": features });
    if let Some(path) = instructions {
        config["model_instructions_file"] = serde_json::json!(path);
    }
    if let Some(model) = model {
        config["model"] = serde_json::json!(model);
    }
    config.to_string()
}

/// A bounded model identifier for the session's Codex configuration map.
pub fn valid_codex_model(model: &str) -> bool {
    !model.is_empty()
        && model.len() <= 512
        && !model.chars().any(|c| c.is_whitespace() || c.is_control())
}
/// The one agent a Cortex OpenCode process runs as (OpenCode's `mode` option).
pub const OPENCODE_AGENT: &str = "cortex";
/// OpenCode tools a Cortex session is never offered. `read`, `edit`, `write`,
/// `patch` and `shell` have Cortex replacements the gateway checks and records
/// (`project_read`, `project_write`/`project_edit`, `command_run`); `patch` is
/// not offered by OpenCode 2.4.5 and is denied so a later version cannot add it.
pub const OPENCODE_DENIED_TOOLS: &[&str] = &[
    "read",
    "glob",
    "grep",
    "edit",
    "write",
    "patch",
    "shell",
    "task",
    "question",
    "skill",
    "opencode_*",
];
/// The configuration every Cortex-launched OpenCode process runs with, passed in
/// `OPENCODE_CONFIG_CONTENT` (it layers over the owner's own configuration, which
/// keeps defining their providers and logins).
///
/// - One primary agent, [`OPENCODE_AGENT`]: `build`, `plan` and `title` are disabled
///   and the two built-in agent plugins are removed, so the session's `mode` option
///   offers only `cortex`. Without it OpenCode offers `build` and `plan`, the
///   runtime's mode check refuses the start (`restricted_mode_unavailable`) and
///   every coordinator or worker launch fails before its first turn.
/// - Permissions are deny-by-default. File reads and writes and commands go through
///   Cortex like every engine: the native `read`, `edit`, `write`, `patch` and
///   `shell` tools are not offered (`project_read`, `project_write`,
///   `project_edit`, `command_run`). The native `glob`, `grep`, `webfetch` and
///   `websearch` tools (no Cortex equivalent) and an `external_directory` access
///   ask (`session/request_permission`, answered by the runtime's path-aware
///   classifier exactly as for the other engines); `execute` (Code Mode, the only
///   way to reach MCP tools) is available; every MCP tool of the `cortex` gateway
///   and of the attached external servers is allowed because the gateway re-checks
///   channel, role, stage and arguments inside each call. The native `shell`
///   (Claude's `Bash`, Codex's `shell_tool` are off too), OpenCode's own session,
///   worktree and automation tools, media generation, `task`, `question` and
///   `skill` are not offered to the model at all, so commands go through
///   `command_run` and no tool call raises a card for an action the other engines
///   run silently.
/// - No update check and no sharing.
///
/// Session launches attach their private role instruction file before spawning.
pub fn opencode_config_content() -> String {
    opencode_config_for(&[])
}
/// Environment key of [`LaunchSpec::base_environment`] that carries a JSON array
/// of the external MCP server names attached to an OpenCode session.
pub const OPENCODE_MCP_SERVERS: &str = "CORTEX_OPENCODE_MCP_SERVERS";
/// [`opencode_config_content`] with the external MCP servers `servers` allowed
/// like the `cortex` gateway (OpenCode names an MCP tool `<server>_<tool>`,
/// every character outside `[A-Za-z0-9_-]` replaced by `_`).
pub fn opencode_config_for(servers: &[String]) -> String {
    let mut permission = serde_json::Map::new();
    permission.insert("*".into(), "deny".into());
    for ask in [
        "glob",
        "grep",
        "webfetch",
        "websearch",
        "external_directory",
    ] {
        permission.insert(ask.into(), "ask".into());
    }
    permission.insert("execute".into(), "allow".into());
    for deny in OPENCODE_DENIED_TOOLS {
        permission.insert((*deny).into(), "deny".into());
    }
    permission.insert("cortex_*".into(), "allow".into());
    for server in servers {
        let name: String = server
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        if !name.is_empty() && name != OPENCODE_AGENT {
            permission.insert(format!("{name}_*"), "allow".into());
        }
    }
    serde_json::json!({
        "autoupdate": false,
        "share": "disabled",
        "default_agent": OPENCODE_AGENT,
        "plugin": ["-opencode.agent", "-opencode.plan"],
        "agent": {
            OPENCODE_AGENT: {"mode": "primary"},
            "build": {"disable": true},
            "plan": {"disable": true},
            "title": {"disable": true},
        },
        "permission": permission,
    })
    .to_string()
}

pub(crate) fn opencode_config_with_instructions(content: &str, path: &Path) -> Result<String> {
    let path = path
        .to_str()
        .filter(|path| !path.contains(['{', '}', '\n', '\r']))
        .ok_or_else(|| invalid("model_instructions_file", "invalid_opencode_file_reference"))?;
    let invalid_config = || invalid("opencode_config", "invalid_runtime_config");
    let mut config: serde_json::Value =
        serde_json::from_str(content).map_err(|_| invalid_config())?;
    let agent = config
        .get_mut("agent")
        .and_then(|agents| agents.get_mut(OPENCODE_AGENT))
        .and_then(serde_json::Value::as_object_mut)
        .ok_or_else(invalid_config)?;
    agent.insert(
        "prompt".into(),
        serde_json::json!(format!("{{file:{path}}}")),
    );
    Ok(config.to_string())
}
/// An `invalid_arguments` refusal naming the launch field and a static,
/// secret-free reason (never a path or value).
pub(crate) fn invalid(field: &str, reason: &'static str) -> Error {
    Error::InvalidField {
        field: field.to_owned(),
        reason,
    }
}
impl CodexLauncher {
    pub fn new(prepare: impl Fn() -> Result<PathBuf> + Send + Sync + 'static) -> Self {
        Self {
            prepare: Arc::new(prepare),
            servers: vec![],
        }
    }
    /// The MCP relays this session's App Server starts itself.
    pub fn with_mcp_servers(mut self, servers: Vec<RelayEntry>) -> Self {
        self.servers = servers;
        self
    }
    /// Python `pinned_engine_vars`: an absolute path to an existing file.
    pub fn prepare(&self) -> Result<PathBuf> {
        let path = (self.prepare)()?;
        if !path.is_absolute()
            || path.to_str().is_none()
            || path.as_os_str().as_encoded_bytes().contains(&0)
            || !path.is_file()
        {
            return Err(invalid("codex_launcher", "prepared_file_unusable"));
        }
        Ok(path)
    }
}
/// Constructed by service connection policy after install/account/isolation validation.
/// No arbitrary environment overrides or discovered executable fallback.
#[derive(Clone)]
pub struct LaunchSpec {
    pub engine: EngineKind,
    pub executable: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub native_home: PathBuf,
    pub credential_directory: PathBuf,
    pub base_environment: BTreeMap<String, String>,
    /// Codex only: the native Codex launcher prepared at launch.
    pub codex_launcher: Option<CodexLauncher>,
    /// An optional confinement the engine and all its descendants start in; one
    /// that cannot be prepared refuses the launch. Native engines run without one
    /// (owner decision: an engine reads what the owner can).
    pub confinement: Option<ConfinementRequest>,
}
/// The service policy that prepares a launch's confinement, and the session's
/// private broker directories it must keep reachable.
#[derive(Clone)]
pub struct ConfinementRequest {
    pub confiner: Arc<dyn crate::filesystem_view::Confiner>,
    pub exposed: Vec<PathBuf>,
}
impl ConfinementRequest {
    pub fn new(confiner: Arc<dyn crate::filesystem_view::Confiner>) -> Self {
        Self {
            confiner,
            exposed: Vec::new(),
        }
    }
}
impl LaunchSpec {
    /// Show these private broker directories to a confined launch. No effect
    /// on an unconfined launch, which reaches them through their host paths.
    pub fn expose(&mut self, directories: impl IntoIterator<Item = PathBuf>) {
        if let Some(request) = &mut self.confinement {
            request.exposed.extend(directories);
        }
    }
    pub fn environment(&self) -> Result<BTreeMap<String, String>> {
        let named = [
            ("executable", &self.executable, true),
            ("cwd", &self.cwd, false),
            ("native_home", &self.native_home, false),
            ("credential_directory", &self.credential_directory, false),
        ];
        for (field, p, _) in &named {
            if !p.is_absolute()
                || p.to_str().is_none()
                || p.as_os_str().as_encoded_bytes().contains(&0)
            {
                return Err(invalid(field, "not_absolute_text_path"));
            }
        }
        for (field, p, file) in &named {
            if if *file { !p.is_file() } else { !p.is_dir() } {
                return Err(invalid(field, "missing_or_wrong_type"));
            }
        }
        if self.args.iter().any(|v| v.contains('\0')) {
            return Err(invalid("args", "contains_nul"));
        }
        if self.base_environment.values().any(|v| v.contains('\0')) {
            return Err(invalid("base_environment", "contains_nul"));
        }
        if self.codex_launcher.is_some() && self.engine != EngineKind::Codex {
            return Err(invalid("codex_launcher", "engine_not_codex"));
        }
        let mut env = BTreeMap::new();
        // The temp variables name the project's scratch (`cortex_core::project_tmp`); the
        // caller never passes the service's own system temp directory.
        for key in [
            "PATH", "LANG", "LC_ALL", "LC_CTYPE", "TZ", "USER", "LOGNAME",
        ]
        .into_iter()
        .chain(cortex_core::project_tmp::VARIABLES)
        {
            if let Some(v) = self.base_environment.get(key) {
                let v = if key == "PATH" {
                    v.split(':')
                        .filter(|x| {
                            Path::new(x).is_absolute()
                                && !Path::new(x)
                                    .components()
                                    .any(|c| matches!(c, std::path::Component::ParentDir))
                        })
                        .collect::<Vec<_>>()
                        .join(":")
                } else {
                    v.clone()
                };
                env.insert(key.into(), v);
            }
        }
        env.insert(
            "HOME".into(),
            self.native_home.to_string_lossy().into_owned(),
        );
        let (key, path) = match self.engine {
            EngineKind::Codex => ("CODEX_HOME", self.credential_directory.as_path()),
            EngineKind::Claude => ("CLAUDE_CONFIG_DIR", self.credential_directory.as_path()),
            EngineKind::OpenCode => {
                if self
                    .credential_directory
                    .file_name()
                    .and_then(|s| s.to_str())
                    != Some("opencode")
                {
                    return Err(invalid(
                        "credential_directory",
                        "opencode_directory_required",
                    ));
                }
                (
                    "XDG_DATA_HOME",
                    self.credential_directory
                        .parent()
                        .ok_or_else(|| invalid("credential_directory", "parent_required"))?,
                )
            }
        };
        env.insert(key.into(), path.to_string_lossy().into_owned());
        Ok(env)
    }
    /// The environment a launch actually receives: `environment` plus the
    /// prepared Codex launcher, if any, or OpenCode's Cortex configuration.
    pub fn launch_environment(&self) -> Result<BTreeMap<String, String>> {
        let mut env = self.environment()?;
        if self.engine == EngineKind::OpenCode {
            let servers: Vec<String> = self
                .base_environment
                .get(OPENCODE_MCP_SERVERS)
                .and_then(|json| serde_json::from_str(json).ok())
                .unwrap_or_default();
            env.insert(
                "OPENCODE_CONFIG_CONTENT".into(),
                opencode_config_for(&servers),
            );
            env.insert("OPENCODE_DISABLE_PROJECT_CONFIG".into(), "1".into());
            env.insert("OPENCODE_DISABLE_AUTOUPDATE".into(), "1".into());
        }
        if let Some(launcher) = &self.codex_launcher {
            let path = launcher.prepare()?;
            env.insert("CODEX_PATH".into(), path.to_string_lossy().into_owned());
            env.insert("NO_BROWSER".into(), "1".into());
            env.insert(CODEX_CONFIG.into(), codex_thread_config());
            if !launcher.servers.is_empty() {
                let servers = serde_json::to_string(&launcher.servers)
                    .map_err(|_| invalid("codex_mcp_servers", "serialization_failed"))?;
                if servers.contains('\0') {
                    return Err(invalid("codex_mcp_servers", "contains_nul"));
                }
                env.insert(CODEX_MCP_SERVERS.into(), servers);
            }
        }
        Ok(env)
    }
}

#[cfg(test)]
mod launch_diagnostics {
    use super::*;
    /// OpenCode only offers the `cortex` mode the runtime requires when its Cortex
    /// configuration is passed at launch; without it a session offers `build` and
    /// `plan` and the start is refused with `restricted_mode_unavailable`.
    #[test]
    fn an_opencode_launch_carries_the_cortex_agent_configuration() {
        let dir = std::env::temp_dir();
        let data = dir.join(format!("cortex-opencode-env-{}", std::process::id()));
        let credentials = data.join("opencode");
        std::fs::create_dir_all(&credentials).unwrap();
        let spec = |engine| LaunchSpec {
            engine,
            executable: std::env::current_exe().unwrap(),
            args: vec!["acp".into()],
            cwd: dir.clone(),
            native_home: data.clone(),
            credential_directory: credentials.clone(),
            base_environment: BTreeMap::new(),
            codex_launcher: None,
            confinement: None,
        };
        let env = spec(EngineKind::OpenCode).launch_environment().unwrap();
        let config: serde_json::Value =
            serde_json::from_str(&env["OPENCODE_CONFIG_CONTENT"]).unwrap();
        assert_eq!(config["default_agent"], OPENCODE_AGENT);
        assert_eq!(config["agent"][OPENCODE_AGENT]["mode"], "primary");
        assert_eq!(config["agent"]["build"]["disable"], true);
        assert_eq!(config["agent"]["plan"]["disable"], true);
        assert_eq!(
            config["plugin"],
            serde_json::json!(["-opencode.agent", "-opencode.plan"])
        );
        assert_eq!(config["permission"]["*"], "deny");
        assert_eq!(config["permission"]["task"], "deny");
        assert_eq!(config["permission"]["shell"], "deny");
        assert_eq!(config["permission"]["cortex_*"], "allow");
        assert_eq!(config["permission"]["execute"], "allow");
        // Reads, searches, writes and commands go through Cortex; only tools without
        // a Cortex equivalent stay (and ask).
        for tool in ["webfetch", "websearch", "external_directory"] {
            assert_eq!(config["permission"][tool], "ask", "{tool}");
        }
        for tool in ["read", "glob", "grep", "edit", "write", "patch", "shell"] {
            assert_eq!(config["permission"][tool], "deny", "{tool}");
        }
        assert_eq!(env["OPENCODE_DISABLE_PROJECT_CONFIG"], "1");
        assert_eq!(env["OPENCODE_DISABLE_AUTOUPDATE"], "1");
        // The native data home still selects the owner's own OpenCode login.
        assert_eq!(env["XDG_DATA_HOME"], data.to_str().unwrap());
        // Other engines never see OpenCode's configuration.
        for engine in [EngineKind::Codex, EngineKind::Claude] {
            let mut other = spec(engine);
            other.credential_directory = credentials.clone();
            let env = other.launch_environment().unwrap();
            assert!(!env.contains_key("OPENCODE_CONFIG_CONTENT"));
        }
        std::fs::remove_dir_all(data).unwrap();
    }
    /// Every temp-directory variable the caller supplies reaches the engine (they name the
    /// project's scratch); anything outside the fixed allowlist still does not.
    #[test]
    fn the_project_scratch_temp_variables_reach_the_engine() {
        let dir = std::env::temp_dir();
        let data = dir.join(format!("cortex-engine-temp-env-{}", std::process::id()));
        std::fs::create_dir_all(&data).unwrap();
        let scratch = "/work/project/.tmp".to_owned();
        let mut base_environment: BTreeMap<String, String> = cortex_core::project_tmp::VARIABLES
            .iter()
            .map(|name| ((*name).to_owned(), scratch.clone()))
            .collect();
        base_environment.insert("UNLISTED_TEMP".into(), "/tmp".into());
        let spec = LaunchSpec {
            engine: EngineKind::Claude,
            executable: std::env::current_exe().unwrap(),
            args: vec![],
            cwd: dir.clone(),
            native_home: data.clone(),
            credential_directory: data.clone(),
            base_environment,
            codex_launcher: None,
            confinement: None,
        };
        let env = spec.launch_environment().unwrap();
        for name in cortex_core::project_tmp::VARIABLES {
            assert_eq!(env.get(name), Some(&scratch), "{name}");
        }
        assert!(!env.contains_key("UNLISTED_TEMP"));
        std::fs::remove_dir_all(data).unwrap();
    }
    #[test]
    fn a_missing_executable_names_its_field_without_a_path() {
        let dir = std::env::temp_dir();
        let spec = LaunchSpec {
            engine: EngineKind::Codex,
            executable: dir.join("cortex-missing-engine-binary"),
            args: vec![],
            cwd: dir.clone(),
            native_home: dir.clone(),
            credential_directory: dir,
            base_environment: BTreeMap::new(),
            codex_launcher: None,
            confinement: None,
        };
        match spec.environment() {
            Err(Error::InvalidField { field, reason }) => {
                assert_eq!(
                    (field.as_str(), reason),
                    ("executable", "missing_or_wrong_type")
                );
            }
            other => panic!("unexpected {:?}", other.map(|_| ())),
        }
        assert_eq!(
            spec.environment().err().unwrap().to_string(),
            "invalid_arguments"
        );
    }
}
