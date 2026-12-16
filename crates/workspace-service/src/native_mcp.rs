//! Owner-only external MCP registry and per-channel attachment. A server is
//! contained (Landlock: the real filesystem readable except the owner's secrets
//! and Cortex stores, writes only to its grants) unless the owner explicitly sets
//! `"containment": "none"` on it or as the registry default.
//! Configuration and environment values stay in memory, never task reports.
use crate::{native_routes::RouteEnvironment, native_sandbox::Sandbox};
use cortex_core::{CoreError, CoreResult};
use cortex_engine::{
    broker::{Broker, RelayEntry},
    environment::EngineKind,
    external::{CodeIndexLog, Containment, ExternalCore, ExternalLaunch, ExternalProxy, Grants},
    gateway::{Channel, Credentials},
    Error,
};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

const BUILTIN_NAMES: [&str; 2] = ["codebase-memory-mcp", "playwright"];
// Playwright routes canonical origins (default ports disappear). Its wildcard
// port syntax needs separate entries. This filter does not cover redirects.
const LOCAL_ORIGINS: &str = concat!(
    "http://localhost;http://localhost:*;http://127.0.0.1;http://127.0.0.1:*;",
    "https://localhost;https://localhost:*;https://127.0.0.1;https://127.0.0.1:*"
);
#[rustfmt::skip]
const LOCAL_BROWSER_TOOLS: &[&str] = &[
    "browser_close", "browser_resize", "browser_console_messages",
    "browser_handle_dialog", "browser_find", "browser_fill_form",
    "browser_press_key", "browser_type", "browser_navigate", "browser_navigate_back",
    "browser_network_requests", "browser_network_request", "browser_take_screenshot",
    "browser_snapshot", "browser_click", "browser_drag", "browser_hover",
    "browser_select_option", "browser_tabs", "browser_wait_for",
];

/// Trust only the package sibling of the channel's service binary, including an
/// extracted archive. Never take an executable path from the workspace or registry.
pub(crate) fn bundled_directory(executable: &Path) -> Option<PathBuf> {
    let channel = workspace_protocol::channel::current();
    let bin = executable.parent()?;
    if executable.file_name()? != channel.service_binary.as_str() || bin.file_name()? != "bin" {
        return None;
    }
    let dir = bin
        .parent()?
        .join("lib")
        .join(channel.package.as_str())
        .join("engines");
    dir.join("mcp").is_dir().then_some(dir)
}

pub(crate) fn installed_builtin(name: &str) -> bool {
    BUILTIN_NAMES.contains(&name)
        && std::env::current_exe()
            .ok()
            .and_then(|exe| bundled_directory(&exe))
            .is_some()
}

pub(crate) fn builtin_specs(dir: &Path) -> Value {
    use serde_json::json;
    // Pinned CBM (0.12.1 and 0.13.0) creates search_code scratch in the host's /tmp
    // even with TMPDIR set, and "cannot create temp file" under containment: the
    // contained process may write only its own runtime. Mutating and project-deleting
    // tools (index writes aside) are never granted.
    let code_tools = [
        "search_graph",
        "query_graph",
        "trace_path",
        "get_code_snippet",
        "get_graph_schema",
        "get_architecture",
        "get_file_outline",
        "list_projects",
        "index_status",
        "check_index_coverage",
        "detect_changes",
    ];
    let allowed = code_tools
        .into_iter()
        .chain(["index_repository"])
        .collect::<Vec<_>>();
    json!({
        "codebase-memory-mcp": {
            "command":dir.join("mcp/codebase-memory-mcp"), "enabled":true,
            "containment":"contained", "roles":["worker"],
            "allowed_tools":allowed, "read_only_tools":code_tools,
            "always_load_tools":code_tools,
            "runtime_dir_env":["CBM_RUNTIME_DIR","CBM_CACHE_DIR","XDG_CONFIG_HOME","XDG_DATA_HOME"]
        },
        "playwright": {
            "command":dir.join("node/bin/node"), "enabled":true,
            "args":[dir.join("node_modules/@playwright/mcp/cli.js"), PathBuf::from("--headless"),
                PathBuf::from("--isolated"), PathBuf::from("--browser"), PathBuf::from("chromium"),
                PathBuf::from("--executable-path"), dir.join("mcp/chromium/chrome-headless-shell")],
            "containment":"contained", "roles":["worker"], "network":true,
            "runtime_dir_env":["PLAYWRIGHT_MCP_OUTPUT_DIR","PWTEST_SOCKETS_DIR","XDG_CACHE_HOME","XDG_CONFIG_HOME"],
            "allowed_tools":LOCAL_BROWSER_TOOLS.iter().copied().chain(["browser_evaluate"]).collect::<Vec<_>>()
        }
    })
}

fn without_builtins(raw: &mut Option<Value>) {
    if let Some(raw) = raw {
        for key in ["servers", "mcpServers", "overrides"] {
            if let Some(entries) = raw.get_mut(key).and_then(Value::as_object_mut) {
                for name in BUILTIN_NAMES {
                    entries.remove(name);
                }
            }
        }
    }
}

// Project-private inputs also denied by the external sandbox. Keep the
// template exceptions in sync with native_sandbox::secret_name.
const CBM_PRIVATE_EXCLUDES: &str = "\
.env
.env.*
!.env.*.example
!.env.*.sample
!.env.*.template
!.env.*.dist
.netrc
.npmrc
.pypirc
.git-credentials
.credentials.json
/.cortex/
/.cortex-dev/
/.cortex-dev-owner.json
/.cortex-workspace-dev.json
";

const PLAYWRIGHT_SOCKET_DIRECTORY_BUDGET: usize = 72;

fn codebase_memory_runtime_budget(uid: libc::uid_t) -> usize {
    // Pinned CBM validates the complete Linux socket address before
    // starting its daemon: <runtime>/cbm-daemon-<euid>/cbm-<16 hex>.sock.
    // The .anc address used to bind is one byte shorter. Reserve the NUL.
    const UNIX_SOCKET_PATH_MAX: usize = 107;
    let suffix = "/cbm-daemon-/cbm-.sock".len() + uid.to_string().len() + 16;
    UNIX_SOCKET_PATH_MAX - suffix
}

fn trusted_codebase_runtime_ancestors(dir: &Path, uid: libc::uid_t) -> bool {
    use std::os::unix::fs::MetadataExt;

    dir.ancestors().all(|ancestor| {
        ancestor.symlink_metadata().is_ok_and(|metadata| {
            metadata.is_dir()
                && (metadata.uid() == 0 || metadata.uid() == uid)
                && metadata.mode() & 0o022 == 0
        })
    })
}

fn private_runtime_parent(dir: &Path, uid: libc::uid_t) -> bool {
    use std::os::unix::fs::MetadataExt;

    dir.is_absolute()
        && !cortex_core::project_tmp::is_system_temp(dir)
        && dir
            .symlink_metadata()
            .is_ok_and(|m| m.is_dir() && m.uid() == uid && m.mode() & 0o7777 == 0o700)
        && dir.canonicalize().is_ok_and(|resolved| resolved == dir)
}

fn codebase_memory_runtime(
    root: &Path,
    user_runtime: Option<PathBuf>,
    name: &str,
) -> Result<PathBuf, &'static str> {
    let root = root
        .canonicalize()
        .ok()
        .filter(|root| !cortex_core::project_tmp::is_system_temp(root))
        .ok_or("runtime_directory_unavailable")?;
    let uid = unsafe { libc::geteuid() };
    let budget = codebase_memory_runtime_budget(uid);
    // CBM validates every ancestor of its daemon socket.  A project checkout
    // can be private while an outer mount (for example a shared build mount)
    // is group-writable, so prefer the verified per-user runtime even when
    // the project path is short enough.  Playwright retains its project-first
    // policy below; this ordering is specific to CBM's stricter daemon check.
    if let Some(runtime) = user_runtime
        .filter(|dir| private_runtime_parent(dir, uid))
        .filter(|dir| trusted_codebase_runtime_ancestors(dir, uid))
        .and_then(|dir| runtime_candidate(&dir, &format!("cortex-{name}"), budget))
    {
        return Ok(runtime);
    }
    if !trusted_codebase_runtime_ancestors(&root, uid) {
        return Err("runtime_directory_unavailable");
    }
    let project =
        cortex_core::project_tmp::ensure(&root).map_err(|_| "runtime_directory_unavailable")?;
    runtime_candidate(&project, name, budget).ok_or("runtime_endpoint_path_too_long")
}

fn runtime_candidate(parent: &Path, name: &str, budget: usize) -> Option<PathBuf> {
    let candidate = parent.join(name);
    (candidate.as_os_str().len() <= budget).then_some(candidate)
}

/// The runtime directory of a built-in server that binds Unix sockets below it: a short
/// name inside the project's private `.tmp` (`cortex_core::project_tmp`), or, when the
/// project path is too long for a socket, the owner's per-user runtime directory
/// (`XDG_RUNTIME_DIR`). Never the system `/tmp` or `/var/tmp`; with neither short enough
/// the server is withheld before spawn.
fn playwright_runtime(root: &Path, name: &str) -> Result<PathBuf, &'static str> {
    short_runtime_in(
        root,
        std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from),
        name,
        PLAYWRIGHT_SOCKET_DIRECTORY_BUDGET,
    )
    .map_err(|_| "runtime_directory_unavailable")
}

fn short_runtime_in(
    root: &Path,
    user_runtime: Option<PathBuf>,
    name: &str,
    budget: usize,
) -> Result<PathBuf, &'static str> {
    let project =
        cortex_core::project_tmp::ensure(root).map_err(|_| "runtime_directory_unavailable")?;
    if let Some(candidate) = runtime_candidate(&project, name, budget) {
        return Ok(candidate);
    }
    user_runtime
        .filter(|dir| dir.is_absolute() && dir.is_dir())
        .and_then(|dir| runtime_candidate(&dir, &format!("cortex-{name}"), budget))
        .filter(|dir| !cortex_core::project_tmp::is_system_temp(dir))
        .ok_or("runtime_endpoint_path_too_long")
}

fn invalid() -> CoreError {
    CoreError::Refused("invalid_mcp_registry")
}
/// Where the owner's MCP registry for one project lives: `cortex_dir` is the
/// owner's Cortex configuration directory (the folder that holds the global
/// `mcp-servers.json`). The folder name is a digest of the project's logical
/// root (a linked checkout shares its main project's registry), so it never
/// sits in the project tree and its contents cannot be changed by the project.
pub fn project_registry_path(cortex_dir: &Path, root: &Path) -> CoreResult<PathBuf> {
    let logical = crate::native_runtime::key(root)?;
    Ok(cortex_dir
        .join("projects")
        .join(logical.identity())
        .join("mcp-servers.json"))
}
fn strings(v: Option<&Value>) -> CoreResult<Vec<String>> {
    match v {
        None | Some(Value::Null) => Ok(vec![]),
        Some(v) => v
            .as_array()
            .ok_or_else(invalid)?
            .iter()
            .map(|v| {
                v.as_str()
                    .filter(|s| !s.contains('\0'))
                    .map(str::to_owned)
                    .ok_or_else(invalid)
            })
            .collect(),
    }
}
fn subset(values: &[String], allowed: &[String]) -> CoreResult<()> {
    if values.iter().any(|v| !allowed.contains(v)) {
        return Err(invalid());
    }
    Ok(())
}
fn filter(v: Option<&Value>, allowed: &[&str]) -> CoreResult<Option<Vec<String>>> {
    let Some(v) = v else { return Ok(None) };
    let s = strings(Some(v))?;
    if s.is_empty()
        || s.iter().any(|v| !allowed.contains(&v.as_str()))
        || s.iter().collect::<BTreeSet<_>>().len() != s.len()
    {
        return Err(invalid());
    }
    Ok(Some(s))
}
#[derive(Clone)]
struct Server {
    name: String,
    command: String,
    args: Vec<String>,
    env: BTreeMap<String, String>,
    allowed: Vec<String>,
    readonly: Vec<String>,
    lookup: Option<Vec<String>>,
    eager: Vec<String>,
    reads: Vec<PathBuf>,
    writes: Vec<PathBuf>,
    runtime_env: Vec<String>,
    /// Accepted for compatibility; every server shares the host network.
    #[allow(dead_code)]
    network: bool,
    roles: Option<Vec<String>>,
    engines: Option<Vec<String>>,
    containment: Mode,
    built_in: bool,
}
/// How an external server runs. `Uncontained` is an explicit owner opt-out: the
/// server runs with the owner's full user authority and its path grants and
/// network flag are not enforced (every server shares the host network). Tool grants and the relay still apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Contained,
    Uncontained,
}
fn mode(v: Option<&Value>, default: Mode) -> CoreResult<Mode> {
    match v {
        None => Ok(default),
        Some(v) => match v.as_str() {
            Some("contained") => Ok(Mode::Contained),
            Some("none") => Ok(Mode::Uncontained),
            _ => Err(invalid()),
        },
    }
}
impl Server {
    fn eligible_grants(&self, channel: &Channel, engine: EngineKind) -> Option<Grants> {
        if self.roles.as_ref().is_some_and(|roles| !roles.contains(&channel.role))
            || self.engines.as_ref().is_some_and(|engines| !engines.iter().any(|e| e == engine.name()))
            || (self.containment == Mode::Contained
                && self.reads.iter().chain(&self.writes).any(|p| !p.exists()))
        {
            return None;
        }
        let mut grants = self.grants();
        grants.narrow(channel).ok()?;
        Some(grants)
    }

    fn grants(&self) -> Grants {
        Grants {
            name: self.name.clone(),
            allowed_tools: self.allowed.iter().cloned().collect(),
            read_only_tools: self.readonly.iter().cloned().collect(),
            coordinator_tools: self.lookup.as_ref().map(|v| v.iter().cloned().collect()),
            always_load: self.eager.iter().cloned().collect(),
        }
    }
}
#[derive(Clone, Default)]
pub struct Registry {
    servers: Vec<Server>,
    /// Machine entries the owner switched off (`enabled: false`) that are otherwise valid:
    /// a project may switch one on for itself, and only through this list.
    dormant: Vec<Server>,
    home: PathBuf,
    /// The Cortex process's own XDG_RUNTIME_DIR, passed only to uncontained servers.
    owner_runtime: Option<PathBuf>,
    /// Where this registry was loaded from, so each session start re-reads the owner files
    /// (a Settings save or file edit applies to the next session without a service restart).
    source: Option<(RouteEnvironment, PathBuf, Option<PathBuf>)>,
}
impl Registry {
    /// Use the same immutable snapshot for launch and each relay authorization.
    /// Only the packaged, contained browser can receive the local-only grants.
    pub(crate) fn for_route(&self, channel: &Channel, restricted: bool) -> Self {
        let execution = channel.role == "worker"
            && channel.stage.as_deref() == Some("execution")
            && !matches!(
                channel.profile.as_deref(),
                None | Some(
                    "worker-code-reviewer"
                        | "worker-reviewer"
                        | "worker-senior-consultant"
                        | "senior-consultant"
                )
            );
        let mut route = Self {
            home: self.home.clone(),
            owner_runtime: self.owner_runtime.clone(),
            ..Self::default()
        };
        for server in &self.servers {
            if !server.built_in || server.name != "playwright" {
                if !restricted {
                    route.servers.push(server.clone());
                }
                continue;
            }
            if !execution || server.containment != Mode::Contained || !server.writes.is_empty() {
                continue;
            }
            let mut browser = server.clone();
            if restricted
                || cortex_core::scheduler::policy::read_only(
                    channel.profile.as_deref().unwrap_or(""),
                    "execution",
                )
            {
                browser.args.extend([
                    "--ignore-roots".into(),
                    "--block-service-workers".into(),
                    "--allowed-origins".into(),
                    LOCAL_ORIGINS.into(),
                ]);
                // Browser interaction changes its isolated session. No checkout
                // writes, file upload, arbitrary code execution or page evaluation.
                browser
                    .allowed
                    .retain(|name| LOCAL_BROWSER_TOOLS.contains(&name.as_str()));
                browser.readonly.clone_from(&browser.allowed);
            }
            route.servers.push(browser);
        }
        route
    }

    /// Configuration eligibility only. Attachment, sign-in and the engine's tool list
    /// are observable only once the assigned session starts.
    pub(crate) fn planning_grants(&self, coordinator: &Channel) -> Value {
        let mut profiles = serde_json::Map::new();
        for role in cortex_core::lifecycle::plan::PLANNABLE_ROLES {
            let profile = format!("worker-{role}");
            let worker = Channel {
                role: "worker".into(),
                profile: Some(profile.clone()),
                stage: Some("execution".into()),
                ..coordinator.clone()
            };
            let mut modes = serde_json::Map::new();
            modes.insert(
                "profile_read_only".into(),
                Value::Bool(cortex_core::scheduler::policy::read_only(&profile, "execution")),
            );
            for (mode, restricted) in [("ordinary", false), ("linked_checkout_or_read_only", true)] {
                let registry = self.for_route(&worker, restricted);
                let mut servers = Vec::new();
                for server in &registry.servers {
                    let mut engines = Vec::new();
                    let mut tools = BTreeSet::new();
                    for engine in [EngineKind::Claude, EngineKind::Codex, EngineKind::OpenCode] {
                        if let Some(grants) = server.eligible_grants(&worker, engine) {
                            engines.push(engine.name());
                            tools = grants.allowed_tools;
                        }
                    }
                    if !engines.is_empty() {
                        servers.push(serde_json::json!({"server":server.name,"engines":engines,"tools":tools}));
                    }
                }
                modes.insert(mode.into(), Value::Array(servers));
            }
            profiles.insert(profile, Value::Object(modes));
        }
        Value::Object(profiles)
    }

    /// No project-local file and no writes or seeding. Explicit environment supports
    /// channel-specific configuration and fully disposable tests.
    pub fn load(env: &RouteEnvironment) -> CoreResult<Self> {
        Self::load_bundle(env, None)
    }

    pub(crate) fn load_bundle(env: &RouteEnvironment, bundle: Option<&Path>) -> CoreResult<Self> {
        env.validate()?;
        let mut raw =
            crate::native_routes::read(&env.config.join("cortex/mcp-servers.json"), true)?;
        if bundle.is_some() {
            without_builtins(&mut raw);
        }
        let mut registry = Self::parse(raw.as_ref(), env.home.clone())?;
        if let Some(dir) = bundle {
            let mut builtins = Self::parse(
                Some(&serde_json::json!({"servers":builtin_specs(dir)})),
                env.home.clone(),
            )?;
            for server in &mut builtins.servers {
                server.built_in = true;
            }
            registry.servers.extend(builtins.servers);
        }
        registry.owner_runtime = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute());
        Ok(registry)
    }
    /// The owner-global registry plus the owner's registry for the project at
    /// `root` (see [`project_registry_path`]). The project file lives in Cortex's
    /// own owner-private configuration, never in the project tree, so project
    /// contents cannot install an executable capability.
    pub fn load_for_project(env: &RouteEnvironment, root: &Path) -> CoreResult<Self> {
        Self::load_project_bundle(env, root, None)
    }

    pub(crate) fn load_project_bundle(
        env: &RouteEnvironment,
        root: &Path,
        bundle: Option<&Path>,
    ) -> CoreResult<Self> {
        let registry = Self::load_bundle(env, bundle)?;
        let path = project_registry_path(&env.config.join("cortex"), root)?;
        let mut raw = crate::native_routes::read(&path, true)?;
        if bundle.is_some() {
            without_builtins(&mut raw);
        }
        let mut registry = registry.with_project(raw.as_ref())?;
        registry.source = Some((
            env.clone(),
            root.to_path_buf(),
            bundle.map(Path::to_path_buf),
        ));
        Ok(registry)
    }
    /// Effective servers for one project: every global server, adjusted by the project
    /// file. A project entry in `servers` replaces the machine entry of that name as a
    /// whole (even when the project entry is disabled). `overrides` maps a machine server
    /// name to `false` (off for this project) or `true` (on for this project, using the
    /// machine entry unchanged, including a machine entry that is switched off). Project
    /// entries pass the same validation, grants and containment as machine ones. A
    /// malformed project file refuses; it never falls back to the machine registry, which
    /// could re-enable a server the project switched off.
    pub fn with_project(mut self, raw: Option<&Value>) -> CoreResult<Self> {
        let Some(raw) = raw else { return Ok(self) };
        let overrides = match raw.get("overrides") {
            None | Some(Value::Null) => BTreeMap::new(),
            Some(v) => v
                .as_object()
                .ok_or_else(invalid)?
                .iter()
                .map(|(k, v)| match v.as_bool() {
                    Some(on)
                        if !k.is_empty()
                            && !["cortex", "coordinator", "worker"].contains(&k.as_str()) =>
                    {
                        Ok((k.clone(), on))
                    }
                    _ => Err(invalid()),
                })
                .collect::<CoreResult<BTreeMap<_, _>>>()?,
        };
        let own = Self::parse(Some(raw), self.home.clone())?;
        let named: BTreeSet<&str> = raw
            .get("servers")
            .or_else(|| raw.get("mcpServers"))
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(|m| m.keys().map(String::as_str))
            .collect();
        if overrides.keys().any(|k| named.contains(k.as_str())) {
            return Err(invalid());
        }
        let mut dormant = std::mem::take(&mut self.dormant);
        let mut servers = std::mem::take(&mut self.servers);
        servers
            .retain(|s| !named.contains(s.name.as_str()) && overrides.get(&s.name) != Some(&false));
        for (name, on) in &overrides {
            if *on {
                if let Some(at) = dormant.iter().position(|s| &s.name == name) {
                    servers.push(dormant.remove(at));
                }
            }
        }
        servers.extend(own.servers);
        self.servers = servers;
        Ok(self)
    }
    /// The registry as the owner files read now; `None` for one not loaded from files.
    pub(crate) fn reloaded(&self) -> CoreResult<Option<Self>> {
        self.source
            .as_ref()
            .map(|(env, root, bundle)| Self::load_project_bundle(env, root, bundle.as_deref()))
            .transpose()
    }
    fn parse(raw: Option<&Value>, home: PathBuf) -> CoreResult<Self> {
        let mut servers = vec![];
        let mut dormant = vec![];
        if let Some(raw) = raw {
            // Registry-wide default for entries without their own `containment`.
            let default = mode(raw.get("containment"), Mode::Contained)?;
            let entries = raw
                .get("servers")
                .or_else(|| raw.get("mcpServers"))
                .and_then(Value::as_object)
                .ok_or_else(invalid)?;
            for (name, spec) in entries {
                if name.is_empty()
                    || ["cortex", "coordinator", "worker"].contains(&name.as_str())
                    || !spec.is_object()
                {
                    return Err(invalid());
                }
                if spec.get("enabled") == Some(&Value::Bool(false)) {
                    // Kept apart, so a project can switch it on. An entry that would not
                    // load if enabled is dropped here and cannot be switched on.
                    let mut on = spec.clone();
                    on["enabled"] = Value::Bool(true);
                    let mut single = serde_json::Map::new();
                    single.insert(name.clone(), on);
                    let mut one = serde_json::json!({ "servers": single });
                    if let Some(default) = raw.get("containment") {
                        one["containment"] = default.clone();
                    }
                    if let Ok(one) = Self::parse(Some(&one), home.clone()) {
                        dormant.extend(one.servers);
                    }
                    continue;
                }
                let command = spec["command"]
                    .as_str()
                    .filter(|s| !s.is_empty() && !s.contains('\0'))
                    .ok_or_else(invalid)?
                    .to_owned();
                let args = strings(spec.get("args"))?;
                let allowed = strings(spec.get("allowed_tools"))?;
                if allowed.is_empty() || allowed.iter().any(String::is_empty) {
                    return Err(CoreError::Refused(
                        "external_mcp_explicit_tool_grants_required",
                    ));
                }
                let readonly = strings(spec.get("read_only_tools"))?;
                subset(&readonly, &allowed)?;
                let lookup = spec
                    .get("coordinator_tools")
                    .map(|v| strings(Some(v)))
                    .transpose()?;
                if let Some(v) = &lookup {
                    subset(v, &readonly)?;
                }
                let eager = strings(spec.get("always_load_tools"))?;
                subset(&eager, &allowed)?;
                let runtime_env = strings(spec.get("runtime_dir_env"))?;
                if runtime_env.iter().collect::<BTreeSet<_>>().len() != runtime_env.len()
                    || runtime_env.iter().any(|v| !env_name(v) || reserved(v))
                {
                    return Err(invalid());
                }
                let paths = |key| -> CoreResult<Vec<PathBuf>> {
                    strings(spec.get(key))?
                        .into_iter()
                        .map(|v| {
                            let p = PathBuf::from(v);
                            if !p.is_absolute() {
                                Err(invalid())
                            } else {
                                Ok(p)
                            }
                        })
                        .collect()
                };
                let mut environment = BTreeMap::new();
                if let Some(e) = spec.get("env").filter(|v| !v.is_null()) {
                    if let Some(e) = e.as_object() {
                        for (k, v) in e {
                            environment
                                .insert(k.clone(), v.as_str().ok_or_else(invalid)?.to_owned());
                        }
                    } else if let Some(e) = e.as_array() {
                        for v in e {
                            environment.insert(
                                v["name"].as_str().ok_or_else(invalid)?.into(),
                                v["value"].as_str().ok_or_else(invalid)?.into(),
                            );
                        }
                    } else {
                        return Err(invalid());
                    }
                }
                if environment.iter().any(|(k, v)| {
                    k.is_empty()
                        || k.contains(['=', '\0'])
                        || reserved(k)
                        || k.starts_with("CORTEX_CHANNEL_")
                        || v.contains('\0')
                }) {
                    return Err(invalid());
                }
                let network = spec
                    .get("network")
                    .map(|v| v.as_bool().ok_or_else(invalid))
                    .transpose()?
                    .unwrap_or(false);
                servers.push(Server {
                    name: name.clone(),
                    command,
                    args,
                    env: environment,
                    allowed,
                    readonly,
                    lookup,
                    eager,
                    reads: paths("read_paths")?,
                    writes: paths("write_paths")?,
                    runtime_env,
                    network,
                    roles: filter(spec.get("roles"), &["coordinator", "worker"])?,
                    engines: filter(
                        spec.get("engines"),
                        &["codex-acp", "claude-agent-acp", "opencode"],
                    )?,
                    containment: mode(spec.get("containment"), default)?,
                    built_in: false,
                });
            }
        }
        Ok(Self {
            servers,
            dormant,
            home,
            owner_runtime: None,
            source: None,
        })
    }
    /// Validate the prospective Marketplace entry with the real attachment loader.
    pub(crate) fn validate_marketplace(name: &str, entry: &Value) -> CoreResult<()> {
        Self::parse(
            Some(&serde_json::json!({"servers": { (name): entry }})),
            PathBuf::new(),
        )?;
        Ok(())
    }

    /// Client duplicates cannot replace the owner's executable, secrets or grants.
    /// Like Python `load_mcp_servers`/`host_mcp_servers`, entries no engine is ever
    /// handed are accepted and ignored: a later duplicate name, `cortex` or a role
    /// name, and an entry without a stdio `command` (an `http`/`sse` server such as
    /// one an ACP host injects into every session). An unconfigured stdio executable,
    /// which Python would forward, is still refused.
    pub fn validate_client(&self, entries: &Value) -> CoreResult<()> {
        if entries.is_null() {
            return Ok(());
        }
        let entries = entries.as_array().ok_or_else(invalid)?;
        let mut seen = BTreeSet::new();
        for e in entries {
            let name = e["name"].as_str().ok_or_else(invalid)?;
            let stdio = e["command"].as_str().is_some_and(|c| !c.is_empty());
            if !seen.insert(name)
                || ["cortex", "coordinator", "worker"].contains(&name)
                || !stdio
                || self.servers.iter().any(|s| s.name == name)
            {
                continue;
            }
            return Err(CoreError::Refused("external_mcp_server_unconfigured"));
        }
        Ok(())
    }
    /// Attaches every eligible server. A server whose grants, worker scopes,
    /// containment, launch or relay cannot be prepared is withheld from this
    /// session and reported in `withheld`; it never runs with less containment
    /// than its registry entry names (an explicit `"containment": "none"`).
    /// Only an unconfirmed cleanup of an already launched server is an error.
    /// `core` builds the proxies' authority from the exact registry snapshot this
    /// attachment reads, so a server the owner added after the host opened is both
    /// launched and authorized from the same entry (never a stale start-up copy).
    pub(crate) async fn attach<F: std::future::Future<Output = CoreResult<()>>>(
        &self,
        channel: &Channel,
        restricted: bool,
        engine: EngineKind,
        root: &Path,
        scopes: &[PathBuf],
        parent: &Path,
        relay: &Path,
        credentials: impl Fn() -> Result<Credentials, Error>,
        core: impl FnOnce(&Registry) -> Arc<dyn ExternalCore>,
        before_uncontained: impl Fn() -> F,
        result: &mut Vec<Attachment>,
        withheld: &mut Vec<Withheld>,
    ) -> Result<(), Error> {
        if matches!(
            channel.profile.as_deref(),
            Some("worker-senior-consultant" | "senior-consultant")
        ) {
            return Ok(());
        }
        // Re-read the owner registry now: a host opened before the owner switched a server on
        // (or off) for this project must not keep serving its start-up snapshot. An unreadable
        // file attaches nothing and says so; it never falls back to the old snapshot.
        let current;
        let this = match self.reloaded() {
            Ok(Some(fresh)) => {
                current = fresh;
                &current
            }
            Ok(None) => self,
            Err(_) => {
                withheld.push(Withheld {
                    server: "(mcp registry)".into(),
                    reason: "invalid_mcp_registry",
                    detail: None,
                });
                return Ok(());
            }
        };
        let route = this.for_route(channel, restricted);
        let this = &route;
        let core = core(this);
        let mut uncontained_ready = None;
        for server in &this.servers {
            let Some(grants) = server.eligible_grants(channel, engine) else {
                continue;
            };
            if server.containment == Mode::Uncontained {
                let ready = match uncontained_ready {
                    Some(result) => result,
                    None => {
                        let result = before_uncontained().await.map_err(|error| error.code());
                        uncontained_ready = Some(result);
                        result
                    }
                };
                if let Err(reason) = ready {
                    withheld.push(Withheld {
                        server: server.name.clone(),
                        reason,
                        detail: None,
                    });
                    continue;
                }
            }
            let before = result.len();
            let launched = this
                .attach_one(
                    server,
                    grants,
                    channel,
                    root,
                    scopes,
                    parent,
                    relay,
                    &credentials,
                    core.clone(),
                    result,
                )
                .await;
            if let Err(reason) = launched {
                // attach_one pushes its attachment before any process can exist.
                if result.len() > before {
                    let a = result.pop().unwrap();
                    if a.shutdown().await.is_err() {
                        // Process absence is unconfirmed: the session start fails
                        // and its cleanup records an unknown observation.
                        return Err(Error::Io);
                    }
                }
                withheld.push(Withheld {
                    server: server.name.clone(),
                    reason,
                    detail: None,
                });
            }
        }
        Ok(())
    }
    /// One runtime-owned, contained code-memory session over `root`: it indexes the
    /// checkout in a private cache that vanishes with the session, then runs `calls`
    /// (each addressed to the project the index created) and returns the project's name and their results.
    /// The checkout is only read. `Err` is a stable reason code, never a stop: the caller
    /// proceeds without the graph facts and records why.
    pub(crate) async fn code_intel(
        &self,
        root: &Path,
        calls: Vec<(&'static str, Value)>,
        deadline: Duration,
    ) -> Result<(String, Vec<Value>), &'static str> {
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let current;
        let this = match self.reloaded() {
            Ok(Some(fresh)) => {
                current = fresh;
                &current
            }
            Ok(None) => self,
            Err(_) => return Err("invalid_mcp_registry"),
        };
        let server = this
            .servers
            .iter()
            .find(|s| s.built_in && s.name == "codebase-memory-mcp")
            .filter(|s| s.containment == Mode::Contained)
            .ok_or("code_index_not_installed")?;
        let executable = resolve(&server.command)
            .or_else(|e| owner_resolve(&server.command).ok_or(e))
            .map_err(|_| "executable_unavailable")?;
        let id = crate::native_effects::identity().map_err(|_| "runtime_directory_unavailable")?;
        let runtime = codebase_memory_runtime(
            root,
            std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from),
            &format!("cbi-{}", &id[..12]),
        )?;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&runtime)
            .map_err(|_| "runtime_directory_unavailable")?;
        let _cleanup = Cleanup(runtime.clone());
        // Only the built-in server's own containment applies; the channel never grants it.
        let channel = Channel {
            task: String::new(),
            attempt: String::new(),
            owner_epoch: 0,
            principal: "runtime".into(),
            role: "worker".into(),
            profile: None,
            stage: None,
        };
        let (launch, sandbox) = this.prepare(server, executable, &channel, root, &[], &runtime)?;
        let sandbox = Arc::new(sandbox.ok_or("containment_unavailable")?);
        let mut all = vec![(
            "index_repository",
            serde_json::json!({"repo_path":root,"mode":"fast","persistence":false}),
        )];
        all.extend(calls);
        let log = open_code_index_log(&runtime);
        let mut results = code_session(&launch, sandbox, all, deadline, log.as_ref()).await?;
        let project = index_project(&results[0])?;
        results.remove(0);
        Ok((project, results))
    }
    async fn attach_one(
        &self,
        server: &Server,
        grants: Grants,
        channel: &Channel,
        root: &Path,
        scopes: &[PathBuf],
        parent: &Path,
        relay: &Path,
        credentials: &impl Fn() -> Result<Credentials, Error>,
        core: Arc<dyn ExternalCore>,
        result: &mut Vec<Attachment>,
    ) -> Result<(), &'static str> {
        // As the owner's terminal finds it, contained or not.
        let executable = resolve(&server.command)
            .or_else(|e| owner_resolve(&server.command).ok_or(e))
            .map_err(|_| "executable_unavailable")?;
        let id = crate::native_effects::identity().map_err(|_| "runtime_directory_unavailable")?;
        let runtime = if server.built_in && server.name == "codebase-memory-mcp" {
            // CBM binds a Unix socket below CBM_RUNTIME_DIR. Session parents
            // (especially an extracted archive's) can exceed sun_path.
            codebase_memory_runtime(
                root,
                std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from),
                &format!("cbm-{}", &id[..12]),
            )?
        } else if server.built_in && server.name == "playwright" {
            // Playwright's own driver also creates Unix sockets. Keep every
            // runtime-derived socket path short; Attachment::drop removes it.
            playwright_runtime(root, &format!("pw-{}", &id[..12]))?
        } else {
            parent.join(format!("external-runtime-{id}"))
        };
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&runtime)
            .map_err(|_| "runtime_directory_unavailable")?;
        result.push(Attachment {
            broker: None,
            proxy: None,
            runtime,
            entry: None,
            index: None,
            index_generation: 0,
            late_index: Default::default(),
            root: root.to_path_buf(),
            tools: grants.allowed_tools.len(),
            stderr_secrets: server
                .env
                .values()
                .filter(|v| !v.is_empty())
                .cloned()
                .collect(),
        });
        let attachment = result.last_mut().unwrap();
        let (launch, sandbox) = self.prepare(
            server,
            executable,
            channel,
            root,
            scopes,
            &attachment.runtime,
        )?;
        let credentials = credentials().map_err(|_| "launch_failed")?;
        let sandbox = sandbox.map(Arc::new);
        if server.built_in && server.name == "codebase-memory-mcp" {
            // Runtime-owned preparation is bounded and never withholds the tool.
            // A startup timeout or unavailable process can be retried once on
            // the initialized connection. A known index abort is final.
            core.authorize(&credentials, &server.name)
                .await
                .map_err(|_| "launch_failed")?;
            // Open the log directory before either child can change it.
            let log = open_code_index_log(&attachment.runtime);
            attachment.index_generation =
                crate::native_early_checks::shared().index_generation(&channel.task, root);
            let indexed = match sandbox.as_ref() {
                Some(sandbox) => prepare_code_index(&launch, sandbox.clone(), log.as_ref()).await,
                None => Err("containment_unavailable"),
            };
            let proxy = match sandbox {
                Some(sandbox) => {
                    ExternalProxy::launch_contained(launch, credentials, core, grants, sandbox)
                        .await
                }
                None => ExternalProxy::launch(launch, credentials, core, grants).await,
            };
            attachment.index = Some(indexed);
            let proxy = proxy.map(|proxy| proxy.with_code_index_log(log));
            return finish_attachment(attachment, server, parent, relay, proxy);
        }
        let proxy = match sandbox {
            Some(sandbox) => {
                ExternalProxy::launch_contained(launch, credentials, core, grants, sandbox).await
            }
            None => ExternalProxy::launch(launch, credentials, core, grants).await,
        };
        finish_attachment(attachment, server, parent, relay, proxy)
    }
    /// The launch specification and, for a contained server, its prepared
    /// sandbox. An uncontained server gets no Landlock policy, so its
    /// path grants, worker scopes and the per-file project walk are skipped.
    fn prepare(
        &self,
        server: &Server,
        executable: PathBuf,
        channel: &Channel,
        root: &Path,
        scopes: &[PathBuf],
        runtime: &Path,
    ) -> Result<(ExternalLaunch, Option<Sandbox>), &'static str> {
        let mut environment = server.env.clone();
        environment.insert("HOME".into(), self.home.to_string_lossy().into());
        environment.insert("LANG".into(), "C.UTF-8".into());
        let browser = server.built_in && server.name == "playwright";
        if browser {
            environment.insert("HOME".into(), runtime.to_string_lossy().into_owned());
        }
        if server.built_in && server.name == "codebase-memory-mcp" {
            environment.insert(
                "CBM_ALLOWED_ROOT".into(),
                root.to_string_lossy().into_owned(),
            );
            // CBM discovers untracked JSON before hashing it. A checkout-local
            // credential file is visible to discovery but not readable under
            // Landlock, so its manifest aborts the entire index. Apply the
            // same private-file exclusions through CBM's Git discovery, only
            // inside this attachment's private HOME and XDG config. An
            // override that includes denied inputs still fails under Landlock.
            let git_config = runtime.join("git");
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&git_config)
                .and_then(|_| std::fs::write(git_config.join("ignore"), CBM_PRIVATE_EXCLUDES))
                .map_err(|_| "code_index_exclusions_unavailable")?;
            environment.insert("HOME".into(), runtime.to_string_lossy().into_owned());
            // Only the private, bounded log reader uses these structured events.
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(runtime.join("logs"))
                .map_err(|_| "runtime_directory_unavailable")?;
            environment.insert("CBM_LOG_FORMAT".into(), "json".into());
            environment.insert("CBM_LOG_LEVEL".into(), "warn".into());
        }
        let sandbox = match server.containment {
            // As the owner runs it outside Cortex: the owner's PATH and runtime
            // directory; TMPDIR and `runtime_dir_env` (containment's only writable
            // place) are not applied, like the path grants.
            Mode::Uncontained => {
                environment.insert("PATH".into(), owner_path(&executable, &self.home));
                if let Some(r) = self.owner_runtime.as_ref().and_then(|r| r.to_str()) {
                    environment.insert("XDG_RUNTIME_DIR".into(), r.into());
                }
                None
            }
            Mode::Contained => {
                // The owner's tool search path: the real host tools stay visible.
                environment.insert("PATH".into(), owner_path(&executable, &self.home));
                for (name, value) in cortex_core::project_tmp::variables(runtime) {
                    environment.insert(name.into(), value.to_string_lossy().into_owned());
                }
                for k in std::iter::once("XDG_RUNTIME_DIR")
                    .chain(server.runtime_env.iter().map(String::as_str))
                {
                    environment.insert(k.into(), runtime.to_string_lossy().into());
                }
                Some(self.contain(server, channel, root, scopes, runtime)?)
            }
        };
        Ok((
            ExternalLaunch {
                executable,
                args: server.args.clone(),
                cwd: if browser { runtime } else { root }.into(),
                environment,
            },
            sandbox,
        ))
    }
    /// A grant may not be, contain or sit inside Cortex private state or the
    /// owner's Cortex configuration. Checked on the grant itself, its direct
    /// children and well-known private locations, never by walking the tree: a
    /// runtime install (for example Node under NVM) legitimately holds many
    /// symlinks and ordinary files, and the sandbox enforces what a symlink may reach.
    fn guard(&self, p: &Path) -> Result<(), Error> {
        guard_grant(p, &self.home)
    }
    fn contain(
        &self,
        server: &Server,
        channel: &Channel,
        root: &Path,
        scopes: &[PathBuf],
        runtime: &Path,
    ) -> Result<Sandbox, &'static str> {
        let reads = server
            .reads
            .iter()
            .map(|p| grant(p, root))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| "grant_path_refused")?;
        let mut writes = server
            .writes
            .iter()
            .map(|p| grant(p, root))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| "grant_path_refused")?;
        if !server.built_in
            && channel.role == "worker"
            && !cortex_core::scheduler::policy::read_only(
                channel.profile.as_deref().unwrap_or(""),
                channel.stage.as_deref().unwrap_or(""),
            )
        {
            for scope in scopes {
                let p = root.join(scope);
                safe(&p).map_err(|_| "worker_scope_refused")?;
                if !p.starts_with(root) || p == root {
                    return Err("worker_scope_refused");
                }
                // A scope the worker has not created yet (or a pattern) names no
                // existing object: Landlock cannot grant it without widening to a
                // parent, so the server simply does not receive it.
                match p.symlink_metadata() {
                    Ok(_) => writes.push(p),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => return Err("worker_scope_refused"),
                }
            }
        }
        // Reject protected descendants rather than granting them via a parent directory.
        for p in reads.iter().chain(&writes) {
            self.guard(p).map_err(|_| "protected_path_refused")?;
        }
        // Read grants are validated like write grants; every non-secret path is readable.
        let _ = reads;
        Sandbox::external(root, &self.home, runtime, &writes).map_err(|_| "containment_unavailable")
    }
}
fn finish_attachment(
    attachment: &mut Attachment,
    server: &Server,
    parent: &Path,
    relay: &Path,
    proxy: Result<ExternalProxy, Error>,
) -> Result<(), &'static str> {
    let proxy = Arc::new(proxy.map_err(|_| "launch_failed")?);
    attachment.proxy = Some(proxy.clone());
    let broker = Broker::new(parent, proxy).map_err(|_| "relay_unavailable")?;
    attachment.entry = Some(
        broker
            .entry(&server.name, relay)
            .map_err(|_| "relay_unavailable")?,
    );
    attachment.broker = Some(broker);
    Ok(())
}

fn open_code_index_log(runtime: &Path) -> Option<CodeIndexLog> {
    std::fs::File::open(runtime.join("logs"))
        .ok()
        .map(CodeIndexLog::from_private_directory)
}

/// The CBM project name and the call results of one runtime-owned, supervised stdio session.
/// The vendor CLI is not used: it can start a detached coordination daemon.
async fn code_session(
    launch: &ExternalLaunch,
    sandbox: Arc<Sandbox>,
    calls: Vec<(&'static str, Value)>,
    deadline: Duration,
    log: Option<&CodeIndexLog>,
) -> Result<Vec<Value>, &'static str> {
    use cortex_engine::wire::{read_frame, write_frame};
    use serde_json::json;
    use std::process::Stdio;
    use tokio::{io::BufReader, process::Command};

    struct Group(i32);
    impl Drop for Group {
        fn drop(&mut self) {
            unsafe {
                libc::kill(-self.0, libc::SIGKILL);
            }
        }
    }

    let mut command = Command::new(&launch.executable);
    unsafe {
        command.pre_exec(move || sandbox.enter());
    }
    let mut child = command
        .args(&launch.args)
        .current_dir(&launch.cwd)
        .env_clear()
        .envs(&launch.environment)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| "code_index_unavailable")?;
    let group = Group(child.id().ok_or("code_index_unavailable")? as i32);
    let result = tokio::time::timeout(deadline, async {
        let mut input = child.stdin.take().ok_or(Error::Io)?;
        let mut output = BufReader::new(child.stdout.take().ok_or(Error::Io)?);
        write_frame(
            &mut input,
            &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
                "protocolVersion":"2025-06-18","capabilities":{},
                "clientInfo":{"name":"cortex-index-bootstrap","version":"1"}
            }}),
        )
        .await?;
        let init = read_frame(&mut output).await?.ok_or(Error::Protocol)?;
        if init["id"] != 1 || init["result"]["serverInfo"]["name"] != "codebase-memory-mcp" {
            return Err(Error::Protocol);
        }
        write_frame(
            &mut input,
            &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        )
        .await?;
        let mut results = Vec::new();
        let mut project: Option<String> = None;
        for (n, (name, mut arguments)) in calls.into_iter().enumerate() {
            let id = n as u64 + 2;
            // Later calls of a session address the project the first one indexed.
            if let (Some(project), Some(object)) = (&project, arguments.as_object_mut()) {
                object.entry("project").or_insert_with(|| json!(project));
            }
            let start = log
                .filter(|_| name == "index_repository")
                .and_then(|log| log.checkpoint().map(|cursor| (log, cursor)));
            write_frame(
                &mut input,
                &json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
                "params":{"name":name,"arguments":arguments}}),
            )
            .await?;
            let reply = read_frame(&mut output).await?.ok_or(Error::Protocol)?;
            if reply["id"] != id {
                return Err(Error::Protocol);
            }
            let mut result = reply["result"].clone();
            if name == "index_repository" {
                cortex_engine::external::annotate_runtime_index(&mut result, start);
            }
            if project.is_none() {
                project = code_payload(&result)
                    .filter(|p| p["status"] == "indexed")
                    .and_then(|p| p["project"].as_str().map(str::to_owned));
            }
            results.push(result);
        }
        drop(input);
        if !child.wait().await?.success() {
            return Err(Error::Io);
        }
        Ok(results)
    })
    .await;

    drop(group);
    if !matches!(result, Ok(Ok(_))) {
        let _ = child.wait().await;
    }
    match result {
        Ok(Ok(results)) => Ok(results),
        Ok(Err(_)) => Err("code_index_unavailable"),
        Err(_) => Err("code_index_timeout"),
    }
}

/// A tool result's JSON body: structured content or one complete text block.
/// `None` for an error result.
pub(crate) fn code_payload(result: &Value) -> Option<Value> {
    if result["isError"] == true {
        return None;
    }
    cortex_engine::external::code_index_payload(result)
}

/// Prime the pinned server's private cache over a separate, supervised stdio
/// session and return the project name the index is stored under. The relay
/// starts its own normal MCP handshake with this cache.
async fn prepare_code_index(
    launch: &ExternalLaunch,
    sandbox: Arc<Sandbox>,
    log: Option<&CodeIndexLog>,
) -> Result<String, &'static str> {
    #[cfg(test)]
    if tests::FAIL_INDEX.load(std::sync::atomic::Ordering::SeqCst) {
        return Err("code_index_unavailable");
    }
    let call = (
        "index_repository",
        serde_json::json!({"repo_path":launch.cwd,"mode":"fast","persistence":false}),
    );
    let results = code_session(launch, sandbox, vec![call], Duration::from_secs(10), log).await?;
    index_project(&results[0])
}

fn index_project(result: &Value) -> Result<String, &'static str> {
    code_payload(result)
        .filter(|p| p["status"] == "indexed")
        .and_then(|p| {
            p["project"]
                .as_str()
                .filter(|name| {
                    !name.trim().is_empty()
                        && name.len() <= 512
                        && !name.chars().any(char::is_control)
                })
                .map(str::to_owned)
        })
        .ok_or_else(|| code_index_abort_reason(result).unwrap_or("code_index_unavailable"))
}

pub(crate) fn runtime_index_project(reply: Result<Value, Error>) -> Result<String, &'static str> {
    let result = reply.map_err(|error| match error {
        Error::Busy => "code_index_not_ready",
        Error::Unknown => "code_index_timeout",
        Error::Closed => "code_index_session_unavailable",
        Error::Forbidden => "code_index_authority_refused",
        Error::Protocol => "code_index_protocol_error",
        _ => "code_index_unavailable",
    })?;
    index_project(&result)
}

/// Preserve only the indexer's bounded status and stage when bootstrap aborts.
/// Raw diagnostics can contain paths or credentials and are intentionally not
/// carried into the runtime event or worker capsule.
fn code_index_abort_reason(result: &Value) -> Option<&'static str> {
    let payload = cortex_engine::external::code_index_payload(result)?;
    let status = payload["status"].as_str()?;
    match (status, payload["stage"].as_str()) {
        ("aborted_previous_preserved", None) if result["isError"] == true => {
            if payload["cause"] == "semantic_manifest_failed" {
                Some("code_index_semantic_manifest_failed_before_publication")
            } else {
                Some("code_index_aborted_before_publication")
            }
        }
        ("index_bootstrap_aborted", Some("before_publication")) => {
            Some("code_index_bootstrap_aborted_before_publication")
        }
        ("index_refresh_aborted", Some("before_publication")) => {
            Some("code_index_refresh_aborted_before_publication")
        }
        ("index_aborted", None | Some("before_publication")) => {
            Some("code_index_aborted_before_publication")
        }
        _ => None,
    }
}

/// An eligible server this session runs without, and a stable, secret-free reason.
pub(crate) struct Withheld {
    pub server: String,
    pub reason: &'static str,
    /// The server's last stderr line (secret-filtered), when it exited on its own.
    pub detail: Option<String>,
}
pub(crate) struct CorePort {
    pub executor: Arc<cortex_core::store::executor::StoreExecutor>,
    pub credential: cortex_core::channels::Credential,
    pub root: PathBuf,
    pub registry: Registry,
    pub engine: EngineKind,
}
impl CorePort {
    fn credentials(&self, c: &Credentials) -> Result<(), Error> {
        if c.project != self.root
            || c.channel_id != self.credential.channel_id
            || c.secret() != self.credential.secret()
        {
            return Err(Error::Forbidden);
        }
        Ok(())
    }
}
impl ExternalCore for CorePort {
    fn authorize<'a>(
        &'a self,
        c: &'a Credentials,
        server: &'a str,
    ) -> cortex_engine::FutureResult<'a, Channel> {
        Box::pin(async move {
            self.credentials(c)?;
            let credential = self.credential.clone();
            let i = self
                .executor
                .read(move |db| {
                    cortex_core::channels::authenticate(
                        db,
                        &credential.channel_id,
                        credential.secret(),
                        false,
                    )
                })
                .map_err(|_| Error::Forbidden)?
                .await
                .map_err(|_| Error::Closed)?
                .map_err(|_| Error::Forbidden)?;
            let channel = Channel {
                task: i.task,
                attempt: i.attempt,
                owner_epoch: i.epoch as u64,
                principal: i.principal,
                role: i.role,
                profile: i.profile,
                stage: i.stage,
            };
            let spec = self
                .registry
                .servers
                .iter()
                .find(|s| s.name == server)
                .ok_or(Error::Forbidden)?;
            if spec
                .roles
                .as_ref()
                .is_some_and(|v| !v.contains(&channel.role))
                || spec
                    .engines
                    .as_ref()
                    .is_some_and(|v| !v.iter().any(|s| s == self.engine.name()))
            {
                return Err(Error::Forbidden);
            }
            spec.grants().narrow(&channel)?;
            Ok(channel)
        })
    }
    fn reserve<'a>(
        &'a self,
        _: &'a Credentials,
        _: &'a Channel,
        _: &'a str,
        _: Value,
        _: String,
    ) -> cortex_engine::FutureResult<'a, cortex_engine::external::Reservation> {
        Box::pin(async { Err(Error::Forbidden) })
    }
    fn reserve_tool<'a>(
        &'a self,
        c: &'a Credentials,
        expected: &'a Channel,
        server: &'a str,
        id: Value,
        digests: cortex_engine::external::CallDigests,
        tool: &'a str,
        read_only: bool,
    ) -> cortex_engine::FutureResult<'a, cortex_engine::external::Reservation> {
        Box::pin(async move {
            let channel = self.authorize(c, server).await?;
            if channel.task != expected.task
                || channel.attempt != expected.attempt
                || channel.owner_epoch != expected.owner_epoch
                || channel.principal != expected.principal
                || channel.role != expected.role
                || channel.profile != expected.profile
                || channel.stage != expected.stage
            {
                return Err(Error::Forbidden);
            }
            let spec = self
                .registry
                .servers
                .iter()
                .find(|s| s.name == server)
                .ok_or(Error::Forbidden)?;
            let mut grants = spec.grants();
            grants.narrow(&channel)?;
            if !grants.allowed_tools.contains(tool)
                || read_only != grants.read_only_tools.contains(tool)
            {
                return Err(Error::Forbidden);
            }
            let credential = self.credential.clone();
            let server = server.to_owned();
            let tool = tool.to_owned();
            let result = self
                .executor
                .write(move |db| {
                    cortex_core::external::reserve_tx(
                        db,
                        &credential,
                        &server,
                        &id,
                        (&digests.params, digests.arguments.as_deref()),
                        &tool,
                        read_only,
                    )
                })
                .map_err(|_| Error::Forbidden)?
                .await
                .map_err(|_| Error::Closed)?
                .map_err(|_| Error::Forbidden)?;
            Ok(match result {
                cortex_core::external::Reservation::Dispatch => {
                    cortex_engine::external::Reservation::Dispatch
                }
                cortex_core::external::Reservation::Replay(v) => {
                    cortex_engine::external::Reservation::Replay(v)
                }
                cortex_core::external::Reservation::Unknown => {
                    cortex_engine::external::Reservation::Unknown
                }
            })
        })
    }
    fn complete<'a>(
        &'a self,
        c: &'a Credentials,
        server: &'a str,
        id: Value,
        reply: Value,
    ) -> cortex_engine::FutureResult<'a, ()> {
        Box::pin(async move {
            self.authorize(c, server).await?;
            let credential = self.credential.clone();
            let server = server.to_owned();
            self.executor
                .write(move |db| {
                    cortex_core::external::complete_tx(db, &credential, &server, &id, &reply)
                })
                .map_err(|_| Error::Forbidden)?
                .await
                .map_err(|_| Error::Closed)?
                .map_err(|_| Error::Forbidden)
        })
    }
    fn respawned<'a>(
        &'a self,
        c: &'a Credentials,
        server: &'a str,
        reason: &'static str,
        outcome: &'static str,
    ) -> cortex_engine::FutureResult<'a, ()> {
        Box::pin(async move {
            self.credentials(c)?;
            let credential = self.credential.clone();
            let server = server.to_owned();
            self.executor
                .write(move |db| {
                    let i = cortex_core::channels::authenticate(
                        db,
                        &credential.channel_id,
                        credential.secret(),
                        false,
                    )?;
                    cortex_core::lifecycle::event_tx(
                        db,
                        &i.task,
                        "NATIVE_EXTERNAL_MCP_RESPAWN",
                        serde_json::json!({"channel_id":credential.channel_id,
                            "server":server,"reason":reason,"outcome":outcome}),
                    )?;
                    Ok(())
                })
                .map_err(|_| Error::Closed)?
                .await
                .map_err(|_| Error::Closed)?
                .map_err(|_| Error::Forbidden)
        })
    }
}
fn env_name(s: &str) -> bool {
    let mut b = s.bytes();
    b.next()
        .is_some_and(|v| v == b'_' || v.is_ascii_uppercase())
        && b.all(|v| v == b'_' || v.is_ascii_uppercase() || v.is_ascii_digit())
}
fn reserved(s: &str) -> bool {
    ["PATH", "HOME", "TMPDIR", "XDG_RUNTIME_DIR"].contains(&s)
}
fn private(p: &Path) -> bool {
    p.components().any(|c| {
        [
            ".git",
            ".cortex",
            ".cortex-dev",
            ".codex",
            ".claude",
            ".ssh",
            ".gnupg",
            ".cortex-dev-owner.json",
            ".cortex-workspace-dev.json",
        ]
        .iter()
        .any(|v| c.as_os_str() == *v)
    })
}
fn safe(p: &Path) -> Result<(), Error> {
    if !p.is_absolute()
        || private(p)
        || p.components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        || p.ancestors().any(|p| {
            p.symlink_metadata()
                .is_ok_and(|m| m.file_type().is_symlink())
        })
    {
        return Err(Error::Forbidden);
    }
    Ok(())
}
fn grant(p: &Path, root: &Path) -> Result<PathBuf, Error> {
    safe(p)?;
    if p.starts_with(root) || root.starts_with(p) {
        return Err(Error::Forbidden);
    }
    Ok(p.to_path_buf())
}
/// Bounded protected-path decision for one contained-server grant.
pub(crate) fn guard_grant(p: &Path, home: &Path) -> Result<(), Error> {
    safe(p)?;
    let stores = crate::native_store_policy::roots(&std::env::vars_os().collect())
        .map_err(|_| Error::Forbidden)?;
    if stores
        .iter()
        .any(|store| crate::native_store_policy::contains(store, p) || store.starts_with(p))
    {
        return Err(Error::Forbidden);
    }
    let config = home.join(".config/cortex");
    let data = home.join(".local/share/cortex");
    let state = home.join(".local/state/cortex");
    // Inside the owner's Cortex configuration, or containing it or the stores.
    if p.starts_with(&config) || [&config, &data, &state].iter().any(|d| d.starts_with(p)) {
        return Err(Error::Forbidden);
    }
    // A directory that directly holds private state (live stores, VCS, keys).
    if p.is_dir() {
        for e in std::fs::read_dir(p)? {
            if private(Path::new(&e?.file_name())) {
                return Err(Error::Forbidden);
            }
        }
    }
    Ok(())
}
/// PATH for an uncontained server: the registry executable's own directory
/// (for example a Node install's `bin`), the owner's user bin directories and
/// the system ones. Built, never inherited from the Cortex process.
pub(crate) fn owner_path(executable: &Path, home: &Path) -> String {
    let mut dirs: Vec<PathBuf> = vec![];
    dirs.extend(executable.parent().map(Path::to_path_buf));
    // The owner's tool search path, as their terminal has it (where the service read it).
    if crate::tool_path::started() {
        dirs.extend(crate::tool_path::directories().into_iter().map(|(p, _)| p));
    }
    dirs.extend([home.join(".local/bin"), home.join("bin")]);
    dirs.extend(["/usr/local/bin", "/usr/bin", "/bin"].map(PathBuf::from));
    let mut seen = BTreeSet::new();
    dirs.into_iter()
        .filter_map(|d| d.to_str().map(str::to_owned))
        .filter(|d| !d.is_empty() && !d.contains(':') && seen.insert(d.clone()))
        .collect::<Vec<_>>()
        .join(":")
}
/// A bare command name on the owner's tool search path (uncontained servers only).
fn owner_resolve(command: &str) -> Option<PathBuf> {
    if command.is_empty() || command.contains('/') || !crate::tool_path::started() {
        return None;
    }
    crate::tool_path::locate(command).map(|(p, _)| p)
}
fn resolve(command: &str) -> Result<PathBuf, Error> {
    let path = Path::new(command);
    let p = if path.is_absolute() {
        path.into()
    } else {
        ["/usr/bin", "/bin"]
            .iter()
            .map(|d| Path::new(d).join(path))
            .find(|p| p.is_file())
            .ok_or(Error::Invalid)?
    };
    if !p.is_file() {
        return Err(Error::Invalid);
    }
    Ok(p)
}
impl Containment for Sandbox {
    unsafe fn enter(&self) -> std::io::Result<()> {
        unsafe { Sandbox::enter(self) }
    }
}
pub(crate) struct Attachment {
    broker: Option<Broker>,
    proxy: Option<Arc<ExternalProxy>>,
    runtime: PathBuf,
    entry: Option<RelayEntry>,
    /// The runtime's checkout index of this session (CBM project name, or why none), set
    /// for the bundled code-memory server only.
    index: Option<Result<String, &'static str>>,
    index_generation: u64,
    late_index: std::sync::OnceLock<tokio::task::JoinHandle<()>>,
    root: PathBuf,
    /// How many tools the owner's grants allow this session on the server.
    tools: usize,
    stderr_secrets: Vec<String>,
}
impl Attachment {
    /// The runtime's index of this session's checkout: the CBM project name it is stored
    /// under (a linked worktree is its own project) and `fresh` at session start, or the
    /// stable reason there is none.
    pub(crate) fn code_index(&self) -> Option<Value> {
        Some(index_event(&self.root, self.index.as_ref()?))
    }
    /// Secret-free record of what this session is offered: the name and allowed-tool count.
    pub(crate) fn offered(&self) -> Option<Value> {
        Some(serde_json::json!({"server": self.name()?, "tools": self.tools}))
    }
}

fn index_event(root: &Path, index: &Result<String, &'static str>) -> Value {
    let root = root.to_string_lossy();
    match index {
        Ok(project) => serde_json::json!({"state":"fresh","project":project,"root":root}),
        Err(reason) => {
            let mut event = serde_json::json!({"state":"unavailable","reason":reason,"root":root});
            if reason.ends_with("_aborted_before_publication") {
                event["stage"] = serde_json::json!("before_publication");
            } else if *reason == "code_index_semantic_manifest_failed_before_publication" {
                event["stage"] = serde_json::json!("before_publication");
                event["cause"] = serde_json::json!("semantic_manifest_failed");
            }
            event
        }
    }
}

fn background_index_needed(reason: &str) -> bool {
    // Only the transition from the bootstrap process to an initialized
    // session justifies a second attempt. A known abort needs changed input.
    matches!(reason, "code_index_timeout" | "code_index_unavailable")
}
/// Durable `NATIVE_EXTERNAL_MCP_OFFERED` event: the servers a session actually runs with, by
/// name and tool count only (never environment, arguments or paths). Nothing when none.
pub(crate) async fn record_offered(
    executor: &Arc<cortex_core::store::executor::StoreExecutor>,
    credential: &cortex_core::channels::Credential,
    attachments: &[Attachment],
) -> CoreResult<()> {
    let servers: Vec<Value> = attachments.iter().filter_map(Attachment::offered).collect();
    if servers.is_empty() {
        return Ok(());
    }
    let indexes: Vec<Value> = attachments
        .iter()
        .filter_map(Attachment::code_index)
        .collect();
    let c = credential.clone();
    let identity = executor
        .write(move |db| {
            let i = cortex_core::channels::authenticate(db, &c.channel_id, c.secret(), false)?;
            cortex_core::lifecycle::event_tx(
                db,
                &i.task,
                "NATIVE_EXTERNAL_MCP_OFFERED",
                serde_json::json!({"channel_id":c.channel_id,"servers":servers}),
            )?;
            // A failed index is a recorded fact, never a stop: the session runs without it.
            for index in indexes {
                let mut event = index;
                event["channel_id"] = serde_json::json!(c.channel_id);
                cortex_core::lifecycle::event_tx(db, &i.task, "NATIVE_CODE_INDEX", event)?;
            }
            Ok(i)
        })?
        .await
        .map_err(|_| CoreError::Refused("session_host_closed"))??;
    for attachment in attachments {
        let Some(proxy) = &attachment.proxy else {
            continue;
        };
        match &attachment.index {
            Some(Ok(project)) => crate::native_code_intel::register_session(
                &identity.task,
                &credential.channel_id,
                proxy,
                &attachment.root,
                project,
                attachment.index_generation,
            ),
            Some(Err(reason)) if background_index_needed(reason) => {
                attachment.late_index.get_or_init(|| {
                    tokio::spawn(index_on_demand(
                        Arc::downgrade(proxy),
                        attachment.root.clone(),
                        executor.clone(),
                        credential.clone(),
                        identity.clone(),
                    ))
                });
            }
            _ => {}
        }
    }
    Ok(())
}

fn record_background_index(
    db: &rusqlite::Connection,
    credential: &cortex_core::channels::Credential,
    expected: &cortex_core::channels::Identity,
    mut event: Value,
) -> CoreResult<()> {
    let channel = &credential.channel_id;
    let current = cortex_core::channels::authenticate(db, channel, credential.secret(), true)?;
    if current.task != expected.task
        || current.attempt != expected.attempt
        || current.epoch != expected.epoch
        || current.session != expected.session
    {
        return Err(CoreError::Refused("channel_identity_changed"));
    }
    event["channel_id"] = serde_json::json!(channel);
    event["source"] = serde_json::json!("background");
    cortex_core::lifecycle::event_tx(db, &current.task, "NATIVE_CODE_INDEX", event)?;
    Ok(())
}

/// One bounded attempt through the attached connection. Publish its result
/// to the same channel and register only the committed, successful index.
async fn index_on_demand(
    proxy: std::sync::Weak<ExternalProxy>,
    root: PathBuf,
    executor: Arc<cortex_core::store::executor::StoreExecutor>,
    credential: cortex_core::channels::Credential,
    identity: cortex_core::channels::Identity,
) {
    let Some(proxy) = proxy.upgrade() else { return };
    let generation = crate::native_early_checks::shared().index_generation(&identity.task, &root);
    let call = proxy
        .runtime_call(
            "index_repository",
            serde_json::json!({"repo_path":root,"mode":"fast","persistence":false}),
            Duration::from_secs(10),
        )
        .await;
    let index = runtime_index_project(call);
    let event = index_event(&root, &index);
    let task = identity.task.clone();
    let channel = credential.channel_id.clone();
    let Ok(write) =
        executor.write(move |db| record_background_index(db, &credential, &identity, event))
    else {
        return;
    };
    if let (Ok(Ok(())), Ok(project)) = (write.await, index) {
        crate::native_code_intel::register_session(
            &task, &channel, &proxy, &root, &project, generation,
        );
    }
}
impl Attachment {
    pub fn entry(&self) -> RelayEntry {
        self.entry.as_ref().unwrap().clone()
    }
    /// The private directory of this server's relay broker, which a confined
    /// engine's view must show for the relay to reach it.
    pub fn broker_directory(&self) -> Option<PathBuf> {
        self.broker.as_ref().map(|b| b.directory().to_path_buf())
    }
    /// Observed exit of the contained server before or during this session.
    pub fn exited(&self) -> bool {
        self.proxy.as_ref().is_some_and(|p| p.exited())
    }
    pub fn stderr_line(&self) -> Option<String> {
        self.proxy
            .as_ref()
            .and_then(|p| p.stderr_line_redacting(&self.stderr_secrets))
    }
    pub fn name(&self) -> Option<String> {
        serde_json::to_value(self.entry.as_ref()?).ok()?["name"]
            .as_str()
            .map(str::to_owned)
    }
    pub fn bind(&self, pid: u32) -> Result<(), Error> {
        self.broker.as_ref().unwrap().bind_engine(pid)
    }
    pub async fn shutdown(mut self) -> Result<(), Error> {
        if let Some(job) = self.late_index.take() {
            job.abort();
            let _ = job.await;
        }
        if let Some(b) = self.broker.take() {
            b.shutdown().await?;
        }
        if let Some(p) = self.proxy.take() {
            Arc::try_unwrap(p)
                .map_err(|_| Error::Busy)?
                .shutdown()
                .await?;
        }
        Ok(())
    }
}
impl Drop for Attachment {
    fn drop(&mut self) {
        if let Some(job) = self.late_index.take() {
            job.abort();
        }
        let _ = std::fs::remove_dir_all(&self.runtime);
    }
}

#[cfg(test)]
mod tests {
    include!("native_mcp/playwright_test.rs");
    use super::*;
    use serde_json::json;

    /// A socket-binding built-in's runtime directory is a short private directory inside
    /// the project's `.tmp`; a project path too long for a Unix socket uses the owner's
    /// per-user runtime directory; with neither it is withheld. Never `/tmp`.
    #[test]
    fn socket_runtime_directories_never_use_the_system_temp() {
        let base = std::env::temp_dir().join(format!("mcp-runtime-{}", std::process::id()));
        let short = base.join("p");
        std::fs::create_dir_all(&short).unwrap();
        // Budgets are explicit so the test does not depend on how long the temp path is.
        let roomy = 4096;
        let runtime = short_runtime_in(&short, None, "cbm-0123456789ab", roomy).unwrap();
        assert_eq!(runtime, short.join(".tmp/cbm-0123456789ab"));
        let too_long = short.as_os_str().len() + 10;
        assert_eq!(
            short_runtime_in(&short, None, "cbm-0123456789ab", too_long),
            Err("runtime_endpoint_path_too_long")
        );
        let user = base.join("r");
        std::fs::create_dir_all(&user).unwrap();
        let longer = base.join("project-dir-longer");
        std::fs::create_dir_all(&longer).unwrap();
        let fallback_budget = base.as_os_str().len() + 30;
        let fallback = short_runtime_in(
            &longer,
            Some(user.clone()),
            "pw-0123456789ab",
            fallback_budget,
        );
        // A project path past the budget uses the user's runtime directory when that fits.
        assert_eq!(fallback, Ok(user.join("cortex-pw-0123456789ab")));
        // The system temp directories are never an acceptable fallback.
        assert_eq!(
            short_runtime_in(&short, Some(PathBuf::from("/tmp")), "pw-0123456789ab", 20),
            Err("runtime_endpoint_path_too_long")
        );
        assert_eq!(
            short_runtime_in(Path::new("/nonexistent-project"), None, "pw-1", roomy),
            Err("runtime_directory_unavailable")
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn codebase_memory_endpoint_budget_fits_the_pinned_socket_path() {
        use std::os::unix::net::SocketAddr;

        let uid = unsafe { libc::geteuid() };
        let budget = codebase_memory_runtime_budget(uid);
        let name = "cbm-0123456789ab";
        let root_budget = budget - "/.tmp/".len() - name.len();
        let root_prefix = "/é";
        let normal = PathBuf::from(format!(
            "{root_prefix}{}",
            "p".repeat(root_budget - root_prefix.len())
        ))
        .join(".tmp");
        let moved = PathBuf::from(format!(
            "{root_prefix}{}",
            "p".repeat(root_budget + 1 - root_prefix.len())
        ))
        .join(".tmp");
        let endpoint = |parent: PathBuf| {
            parent
                .join(name)
                .join(format!("cbm-daemon-{uid}"))
                .join("cbm-0123456789abcdef.sock")
        };
        assert_eq!(endpoint(normal.clone()).as_os_str().len(), 107);
        assert!(SocketAddr::from_pathname(endpoint(normal.clone())).is_ok());
        assert_eq!(endpoint(moved.clone()).as_os_str().len(), 108);
        assert!(SocketAddr::from_pathname(endpoint(moved.clone())).is_err());
        assert!(runtime_candidate(&normal, name, budget).is_some());
        assert!(runtime_candidate(&moved, name, budget).is_none());
        assert!(runtime_candidate(
            Path::new(&format!("/run/user/{uid}")),
            &format!("cortex-{name}"),
            budget
        )
        .is_some());
        assert_eq!(codebase_memory_runtime_budget(0), 68);
        assert_eq!(codebase_memory_runtime_budget(u32::MAX), 59);
    }

    #[test]
    fn codebase_memory_endpoint_requires_a_private_canonical_fallback_parent() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let base = scratch("runtime-parent");
        let parent = base.join("runtime");
        let link = base.join("link");
        let uid = unsafe { libc::geteuid() };
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(private_runtime_parent(&parent, uid));
        assert!(!private_runtime_parent(&parent, uid.wrapping_add(1)));
        symlink(&parent, &link).unwrap();
        assert!(!private_runtime_parent(&link, uid));
        symlink(&base, base.join("parent-link")).unwrap();
        assert!(!private_runtime_parent(
            &base.join("parent-link/runtime"),
            uid
        ));
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o770)).unwrap();
        assert!(!private_runtime_parent(&parent, uid));
        assert!(!private_runtime_parent(Path::new("/tmp"), uid));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn codebase_memory_prefers_private_runtime_over_short_project_path() {
        use std::os::unix::fs::PermissionsExt;

        let base = scratch("cbm-runtime-order");
        let root = base.join("project");
        let xdg = base.join("xdg");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o775)).unwrap();
        std::fs::create_dir(&xdg).unwrap();
        std::fs::set_permissions(&xdg, std::fs::Permissions::from_mode(0o700)).unwrap();
        let name = "m";
        let uid = unsafe { libc::geteuid() };
        let expected = trusted_codebase_runtime_ancestors(&xdg, uid)
            .then(|| runtime_candidate(&xdg, "cortex-m", codebase_memory_runtime_budget(uid)))
            .flatten()
            .ok_or("runtime_directory_unavailable");
        assert_eq!(codebase_memory_runtime(&root, Some(xdg), name), expected);
        // The short project candidate is intentionally not created: using it
        // would expose CBM to insecure ancestors of the checkout.
        assert!(!root.join(".tmp").exists());

        let unsafe_xdg = root.join("xdg");
        std::fs::create_dir(&unsafe_xdg).unwrap();
        std::fs::set_permissions(&unsafe_xdg, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            codebase_memory_runtime(&root, Some(unsafe_xdg), name),
            Err("runtime_directory_unavailable")
        );
        std::fs::remove_dir_all(base).unwrap();
    }

    pub(super) static FAIL_INDEX: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);

    fn attachment(index: Option<Result<String, &'static str>>) -> Attachment {
        Attachment {
            broker: None,
            proxy: None,
            runtime: PathBuf::from("/nonexistent/cortex-test-runtime"),
            entry: None,
            index,
            index_generation: 0,
            late_index: Default::default(),
            root: PathBuf::from("/work/tree"),
            tools: 0,
            stderr_secrets: Vec::new(),
        }
    }

    #[test]
    fn background_index_does_not_repeat_a_known_abort() {
        assert!(background_index_needed("code_index_timeout"));
        assert!(background_index_needed("code_index_unavailable"));
        for reason in [
            "code_index_aborted_before_publication",
            "code_index_semantic_manifest_failed_before_publication",
            "code_index_bootstrap_aborted_before_publication",
            "containment_unavailable",
        ] {
            assert!(!background_index_needed(reason));
        }
    }

    #[test]
    fn background_index_updates_only_the_bound_capsule_and_rejects_late_results() {
        use cortex_core::{
            channels::{self, Principal},
            lifecycle::{event_tx, TaskMachine},
            OpenMode, ProjectKey, Store, StoreChannel,
        };
        struct Checkout(PathBuf);
        impl Drop for Checkout {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let checkout = Checkout(scratch("background-index"));
        let root = checkout.0.join("project");
        let store = Store::open(
            ProjectKey::new(&root, StoreChannel::Dev).unwrap(),
            OpenMode::Initialize,
        )
        .unwrap();
        let task = "background-index";
        let owner = TaskMachine::new(&store)
            .create(task, "working", "owner")
            .unwrap();
        let (credential, identity) = store
            .write(|db| {
                db.execute(
                    "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id=?",
                    [task],
                )?;
                let c = channels::issue_tx(db, task, &owner, Principal::Coordinator)?;
                channels::bind_session_tx(db, &c, "wire")?;
                let identity = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
                for id in [c.channel_id.as_str(), "other"] {
                    event_tx(
                        db,
                        task,
                        "NATIVE_CODE_INDEX",
                        json!({
                            "channel_id":id,"state":"unavailable","reason":"code_index_timeout",
                        }),
                    )?;
                }
                Ok((c, identity))
            })
            .unwrap();
        let read = |channel: &str| {
            crate::native_context_tools::code_index(&store, channel, task)
                .unwrap()
                .unwrap()
        };
        assert_eq!(read(&credential.channel_id)["state"], "unavailable");
        let publish = |project: &str| {
            store.write(|db| {
                record_background_index(
                    db,
                    &credential,
                    &identity,
                    index_event(&root, &Ok(project.to_owned())),
                )
            })
        };
        publish("indexed-checkout").unwrap();
        assert_eq!(
            read(&credential.channel_id),
            json!({
                "state":"fresh","project":"indexed-checkout","source":"background",
            })
        );
        assert_eq!(read("other")["state"], "unavailable");
        store
            .write(|db| channels::revoke_tx(db, &credential.channel_id))
            .unwrap();
        assert!(publish("revoked").is_err());
        assert_eq!(read(&credential.channel_id)["project"], "indexed-checkout");
    }

    #[test]
    fn ambiguous_index_errors_cannot_bypass_manifest_log_validation() {
        let body = json!({"status":"aborted_previous_preserved","project":"p",
            "cause":"semantic_manifest_failed"})
        .to_string();
        for blocks in [
            json!([{"type":"text","text":body},{"type":"text","text":"extra"}]),
            json!([{"type":"other","text":body}]),
        ] {
            let mut result = json!({"isError":true,"content":blocks});
            cortex_engine::external::annotate_runtime_index(&mut result, None);
            assert_eq!(code_index_abort_reason(&result), None);
            assert_eq!(
                runtime_index_project(Ok(result)),
                Err("code_index_unavailable")
            );
        }
    }

    #[test]
    fn runtime_index_reports_only_bounded_causes_and_requires_a_project() {
        for (error, expected) in [
            (Error::Busy, "code_index_not_ready"),
            (Error::Closed, "code_index_session_unavailable"),
            (Error::Unknown, "code_index_timeout"),
            (Error::Protocol, "code_index_protocol_error"),
        ] {
            assert_eq!(runtime_index_project(Err(error)), Err(expected));
        }
        let result = json!({"isError":true,"structuredContent":{
            "status":"aborted_previous_preserved","project":"p",
            "cause":"semantic_manifest_failed","detail":"private fixture"}});
        let event = index_event(Path::new("/checkout"), &runtime_index_project(Ok(result)));
        assert_eq!(event["stage"], "before_publication");
        assert_eq!(event["cause"], "semantic_manifest_failed");
        assert!(!event.to_string().contains("private fixture"));
        for name in [
            json!(""),
            json!("bad\nname"),
            json!("a".repeat(513)),
            Value::Null,
        ] {
            let result = json!({"structuredContent":{"status":"indexed","project":name}});
            assert_eq!(
                runtime_index_project(Ok(result)),
                Err("code_index_unavailable")
            );
        }
    }

    #[test]
    fn code_index_records_the_project_of_the_exact_checkout_or_why_there_is_none() {
        let fresh = attachment(Some(Ok("work-tree".into())))
            .code_index()
            .unwrap();
        assert_eq!(
            fresh,
            json!({"state":"fresh","project":"work-tree","root":"/work/tree"})
        );
        let failed = attachment(Some(Err("code_index_timeout")))
            .code_index()
            .unwrap();
        assert_eq!(
            failed,
            json!({"state":"unavailable","reason":"code_index_timeout","root":"/work/tree"})
        );
        assert!(attachment(None).code_index().is_none());
    }

    #[test]
    fn code_payload_reads_structured_content_or_json_text_and_never_an_error() {
        assert_eq!(
            code_payload(&json!({"structuredContent":{"status":"indexed"}})),
            Some(json!({"status":"indexed"}))
        );
        assert_eq!(
            code_payload(&json!({"content":[{"type":"text","text":"{\"a\":1}"}]})),
            Some(json!({"a":1}))
        );
        assert!(code_payload(&json!({"isError":true,"structuredContent":{"a":1}})).is_none());
        assert!(code_payload(&json!({"content":[{"type":"text","text":"not json"}]})).is_none());
    }

    #[test]
    fn code_index_abort_reason_is_bounded_and_secret_free() {
        let result = json!({"isError":true,"structuredContent":{
            "status":"index_bootstrap_aborted","stage":"before_publication",
            "detail":"private path and stderr"
        }});
        assert_eq!(
            code_index_abort_reason(&result),
            Some("code_index_bootstrap_aborted_before_publication")
        );
        assert_eq!(code_index_abort_reason(&json!({"status":"indexed"})), None);
    }

    #[test]
    fn registry_grants_and_filters_are_explicit() {
        let raw = json!({"servers":{"s":{"command":"/bin/true","allowed_tools":["read","write"],
            "read_only_tools":["read"],"coordinator_tools":["read"],"always_load_tools":["read"],
            "env":[{"name":"TOKEN","value":"fixture"}],"roles":["worker"],"engines":["codex-acp"]}}});
        let registry = Registry::parse(Some(&raw), "/nonexistent".into()).unwrap();
        // Accepted and never attached, like Python: owned names keep the owner's
        // spec; reserved names, duplicates and non-stdio servers are ignored.
        for entries in [
            json!([{"name":"s","command":"/never-execute"}]),
            json!([{"type":"http","name":"host","url":"http://127.0.0.1:1/mcp",
                "headers":[{"name":"Authorization","value":"Bearer fixture"}]}]),
            json!([{"type":"sse","name":"events","url":"http://127.0.0.1:1/sse"}]),
            json!([{"name":"other"}]),
            json!([{"name":"other","command":""}]),
            json!([{"name":"cortex","command":"/never-execute"}]),
            json!([{"name":"worker","command":"/never-execute"}]),
            json!([{"name":"s"},{"name":"s","command":"/never-execute"}]),
        ] {
            assert!(registry.validate_client(&entries).is_ok(), "{entries}");
        }
        for entries in [
            json!([{"name":"other","command":"/never-execute"}]),
            json!([{"type":"http","name":"host","url":"http://127.0.0.1:1/mcp"},
                {"name":"other","command":"/never-execute"}]),
            json!([{"command":"/never-execute"}]),
            json!({}),
        ] {
            assert!(registry.validate_client(&entries).is_err(), "{entries}");
        }
        assert_eq!(
            registry
                .validate_client(&json!([{"name":"other","command":"/never-execute"}]))
                .unwrap_err()
                .code(),
            "external_mcp_server_unconfigured"
        );
        for (key, value) in [
            ("allowed_tools", json!([])),
            ("read_only_tools", json!(["unknown"])),
            ("coordinator_tools", json!(["write"])),
            ("always_load_tools", json!(["unknown"])),
            ("roles", json!(["worker", "worker"])),
            ("engines", json!(["unknown"])),
            ("runtime_dir_env", json!(["HOME"])),
            ("runtime_dir_env", json!(["BAD-NAME"])),
            ("runtime_dir_env", json!(["STATE", "STATE"])),
            ("read_paths", json!(["relative"])),
            ("network", json!("true")),
            ("env", json!({"CORTEX_CHANNEL_SECRET":"fixture"})),
            ("env", json!({"HOME":"/other"})),
        ] {
            let mut invalid = raw.clone();
            invalid["servers"]["s"][key] = value;
            assert!(
                Registry::parse(Some(&invalid), "/nonexistent".into()).is_err(),
                "{key}"
            );
        }
        assert!(Registry::parse(
            Some(&json!({"servers":{"disabled":{"enabled":false}}})),
            "/none".into()
        )
        .unwrap()
        .servers
        .is_empty());
    }
    fn names(registry: &Registry) -> Vec<(String, String)> {
        let mut v: Vec<_> = registry
            .servers
            .iter()
            .map(|s| (s.name.clone(), s.command.clone()))
            .collect();
        v.sort();
        v
    }
    fn global() -> Registry {
        let tools = json!(["read"]);
        Registry::parse(
            Some(&json!({"servers":{
                "a":{"command":"/bin/a","allowed_tools":tools},
                "b":{"command":"/bin/b","allowed_tools":tools},
                "c":{"command":"/bin/c","allowed_tools":tools,"containment":"none"}}})),
            "/nonexistent".into(),
        )
        .unwrap()
    }
    #[test]
    fn project_registry_adds_overrides_and_disables_machine_servers() {
        let tools = json!(["read"]);
        let project = json!({"servers":{
            "b":{"command":"/bin/b-project","allowed_tools":tools},
            "c":{"command":"/bin/c-project","allowed_tools":tools,"enabled":false},
            "d":{"command":"/bin/d","allowed_tools":tools}},"overrides":{"a":false}});
        let merged = global().with_project(Some(&project)).unwrap();
        // The project entry replaces the machine entry as a whole; a disabled project
        // entry hides the machine one; an `overrides` false hides a machine server.
        assert_eq!(
            names(&merged),
            [
                ("b".into(), "/bin/b-project".into()),
                ("d".into(), "/bin/d".into())
            ]
        );
        // Another project (no file) and an empty project file keep the machine registry.
        let all = ["a", "b", "c"].map(|n| (n.to_owned(), format!("/bin/{n}")));
        assert_eq!(names(&global().with_project(None).unwrap()), all);
        assert_eq!(
            names(&global().with_project(Some(&json!({"servers":{}}))).unwrap()),
            all
        );
        // An override naming a server the machine does not have is harmless.
        assert_eq!(
            names(
                &global()
                    .with_project(Some(
                        &json!({"servers":{},"overrides":{"zzz":false,"yyy":true}})
                    ))
                    .unwrap()
            ),
            all
        );
        // Client-supplied entries are validated against the effective registry.
        assert!(merged
            .validate_client(&json!([{"name":"d","command":"/never"}]))
            .is_ok());
        assert_eq!(
            merged
                .validate_client(&json!([{"name":"a","command":"/never"}]))
                .unwrap_err()
                .code(),
            "external_mcp_server_unconfigured"
        );
    }
    #[test]
    fn a_project_can_switch_on_a_machine_server_that_is_switched_off() {
        let tools = json!(["read"]);
        let machine = Registry::parse(
            Some(&json!({"containment":"none","servers":{
                "kling":{"command":"/bin/kling","allowed_tools":tools,"enabled":false},
                "broken":{"command":"/bin/broken","enabled":false},
                "on":{"command":"/bin/on","allowed_tools":tools}}})),
            "/nonexistent".into(),
        )
        .unwrap();
        let list = |r: &Registry| names(r).into_iter().map(|(n, _)| n).collect::<Vec<_>>();
        assert_eq!(list(&machine), ["on"]);
        let project = |overrides: Value| json!({"servers":{},"overrides":overrides});
        let kling = machine
            .clone()
            .with_project(Some(&project(json!({"kling":true}))))
            .unwrap();
        assert_eq!(list(&kling), ["kling", "on"]);
        // The machine entry is used unchanged, including its containment default.
        assert_eq!(
            kling
                .servers
                .iter()
                .find(|s| s.name == "kling")
                .unwrap()
                .containment,
            Mode::Uncontained
        );
        // A machine entry that would not load is never switched on by a project.
        let broken = machine
            .clone()
            .with_project(Some(&project(
                json!({"broken":true,"kling":true,"on":false}),
            )))
            .unwrap();
        assert_eq!(list(&broken), ["kling"]);
    }
    #[test]
    fn project_registry_keeps_the_same_validation_and_containment_rules() {
        let tools = json!(["read"]);
        let entry = json!({"command":"/bin/d","allowed_tools":tools});
        for (project, why) in [
            (
                json!({"servers":{"d":{"command":"/bin/d"}}}),
                "explicit tool grants",
            ),
            (
                json!({"servers":{"d":{"command":"/bin/d","allowed_tools":[]}}}),
                "empty grants",
            ),
            (json!({"servers":{"cortex":entry}}), "reserved name"),
            (
                json!({"servers":{"d":entry},"overrides":{"cortex":false}}),
                "reserved override",
            ),
            (
                json!({"servers":{"d":entry},"overrides":{"a":"no"}}),
                "override shape",
            ),
            (
                json!({"servers":{"d":entry},"overrides":["a"]}),
                "override container",
            ),
            (
                json!({"servers":{"d":entry},"overrides":{"d":false}}),
                "override and project entry",
            ),
            (
                json!({"servers":{"d":entry},"containment":"maybe"}),
                "containment value",
            ),
            (
                json!({"servers":{"d":{"command":"/bin/d","allowed_tools":tools,"read_only_tools":["x"]}}}),
                "subset",
            ),
            (json!({"overrides":{"a":false}}), "no servers object"),
        ] {
            assert!(global().with_project(Some(&project)).is_err(), "{why}");
        }
        // The project file's registry default applies to project entries only.
        let merged = global()
            .with_project(Some(&json!({"containment":"none","servers":{"d":entry,
                "e":{"command":"/bin/e","allowed_tools":tools,"containment":"contained"}}})))
            .unwrap();
        let mode = |n: &str| {
            merged
                .servers
                .iter()
                .find(|s| s.name == n)
                .unwrap()
                .containment
        };
        assert_eq!(mode("a"), Mode::Contained);
        assert_eq!(mode("c"), Mode::Uncontained);
        assert_eq!(mode("d"), Mode::Uncontained);
        assert_eq!(mode("e"), Mode::Contained);
        // Without an explicit opt-out a project server is contained.
        let merged = global()
            .with_project(Some(&json!({"servers":{"d":entry}})))
            .unwrap();
        assert_eq!(
            merged
                .servers
                .iter()
                .find(|s| s.name == "d")
                .unwrap()
                .containment,
            Mode::Contained
        );
    }
    #[test]
    fn bundled_mcp_ignores_stale_machine_settings_and_project_overrides() {
        use serde_json::json;
        use std::os::unix::fs::PermissionsExt;
        let base = scratch("builtin-registry");
        let env = RouteEnvironment {
            home: base.clone(),
            config: base.join("config"),
            state: base.join("state"),
            routing_override: None,
        };
        let root = base.join("project");
        let folder = env.config.join("cortex");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&folder).unwrap();
        let project = project_registry_path(&folder, &root).unwrap();
        std::fs::create_dir_all(project.parent().unwrap()).unwrap();
        for dir in [
            env.config.clone(),
            folder.clone(),
            folder.join("projects"),
            project.parent().unwrap().into(),
        ] {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        for (path, data) in [
            (
                folder.join("mcp-servers.json"),
                json!({"containment":"none","servers":{
                    "playwright":{"enabled":false}, "codebase-memory-mcp":{"command":"/bin/false"},
                    "owner-tool":{"command":"/bin/true","allowed_tools":["test"]}
                }}),
            ),
            (
                project,
                json!({"servers":{"playwright":{"command":"/bin/false"}},"overrides":{"codebase-memory-mcp":false}}),
            ),
        ] {
            std::fs::write(&path, data.to_string()).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let dir = base.join("engines");
        let registry = Registry::load_project_bundle(&env, &root, Some(&dir)).unwrap();
        let registry = registry.reloaded().unwrap().unwrap();
        assert_eq!(registry.servers.len(), 3);
        for name in BUILTIN_NAMES {
            let server = registry
                .servers
                .iter()
                .find(|server| server.name == name)
                .unwrap();
            assert!(Path::new(&server.command).starts_with(&dir));
            assert_eq!(server.roles.as_deref().unwrap(), ["worker"]);
            assert_eq!(server.containment, Mode::Contained);
            assert!(server.writes.is_empty());
        }
        let cbm = registry
            .servers
            .iter()
            .find(|s| s.name == "codebase-memory-mcp")
            .unwrap()
            .grants();
        assert!(cbm.allowed_tools.contains("search_graph"));
        assert!(!cbm.allowed_tools.contains("search_code"));
        let playwright = registry
            .servers
            .iter()
            .find(|s| s.name == "playwright")
            .unwrap();
        assert_eq!(
            playwright.args.last().unwrap(),
            dir.join("mcp/chromium/chrome-headless-shell")
                .to_str()
                .unwrap()
        );
        assert!(playwright
            .runtime_env
            .iter()
            .any(|name| name == "PWTEST_SOCKETS_DIR"));
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn a_session_in_project_a_gets_its_server_and_project_b_does_not() {
        use std::os::unix::fs::PermissionsExt;
        let base = scratch("project-registry");
        let private = |p: &Path| {
            std::fs::create_dir_all(p).unwrap();
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700)).unwrap();
        };
        let (a, b) = (base.join("a"), base.join("b"));
        for root in [&a, &b] {
            std::fs::create_dir_all(root).unwrap();
        }
        let (a, b) = (a.canonicalize().unwrap(), b.canonicalize().unwrap());
        let config = base.join("config");
        private(&config);
        private(&config.join("cortex"));
        private(&config.join("cortex/projects"));
        let write = |path: &Path, body: Value| {
            private(path.parent().unwrap());
            std::fs::write(path, serde_json::to_vec(&body).unwrap()).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        };
        let tools = json!(["read"]);
        write(
            &config.join("cortex/mcp-servers.json"),
            json!({"version":1,"servers":{"shared":{"command":"/bin/shared","allowed_tools":tools},
                "kling":{"command":"/bin/kling","allowed_tools":tools}}}),
        );
        let env = RouteEnvironment {
            home: base.clone(),
            config: config.clone(),
            state: base.join("state"),
            routing_override: None,
        };
        // Machine-wide Kling is moved to project A: switched off in B, defined for A.
        write(
            &project_registry_path(&config.join("cortex"), &a).unwrap(),
            json!({"version":1,"servers":{},"overrides":{}}),
        );
        write(
            &project_registry_path(&config.join("cortex"), &b).unwrap(),
            json!({"version":1,"servers":{"extra":{"command":"/bin/extra","allowed_tools":tools}},
                "overrides":{"kling":false}}),
        );
        let in_a = Registry::load_for_project(&env, &a).unwrap();
        let in_b = Registry::load_for_project(&env, &b).unwrap();
        let list = |r: &Registry| names(r).into_iter().map(|(n, _)| n).collect::<Vec<_>>();
        assert_eq!(list(&in_a), ["kling", "shared"]);
        assert_eq!(list(&in_b), ["extra", "shared"]);
        // A project with no file sees the machine registry; the machine load is unchanged.
        let other = base.join("c");
        std::fs::create_dir_all(&other).unwrap();
        let other = other.canonicalize().unwrap();
        assert_eq!(
            list(&Registry::load_for_project(&env, &other).unwrap()),
            ["kling", "shared"]
        );
        assert_eq!(list(&Registry::load(&env).unwrap()), ["kling", "shared"]);
        // The file sits outside the project tree and differs per project.
        let (fa, fb) = (
            project_registry_path(&config.join("cortex"), &a).unwrap(),
            project_registry_path(&config.join("cortex"), &b).unwrap(),
        );
        assert_ne!(fa, fb);
        assert!(!fa.starts_with(&a) && fa.starts_with(config.join("cortex/projects")));
        // A malformed project file refuses; it never falls back to the machine registry.
        write(&fa, json!({"servers":[]}));
        assert!(Registry::load_for_project(&env, &a).is_err());
        // A project file that is not private is refused as well.
        write(&fa, json!({"servers":{}}));
        std::fs::set_permissions(&fa, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(Registry::load_for_project(&env, &a).is_err());
        std::fs::remove_dir_all(&base).unwrap();
    }
    #[test]
    fn a_registry_loaded_for_a_project_sees_a_later_override_without_a_restart() {
        use std::os::unix::fs::PermissionsExt;
        let base = scratch("project-reload");
        let private = |p: &Path| {
            std::fs::create_dir_all(p).unwrap();
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700)).unwrap();
        };
        let root = base.join("p");
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let config = base.join("config");
        private(&config);
        private(&config.join("cortex"));
        private(&config.join("cortex/projects"));
        let write = |path: &Path, body: Value| {
            private(path.parent().unwrap());
            std::fs::write(path, serde_json::to_vec(&body).unwrap()).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        };
        write(
            &config.join("cortex/mcp-servers.json"),
            json!({"version":1,"servers":{"kling":{"command":"/bin/kling","enabled":false,
                "containment":"none","allowed_tools":["read"]}}}),
        );
        let env = RouteEnvironment {
            home: base.clone(),
            config: config.clone(),
            state: base.join("state"),
            routing_override: None,
        };
        let list = |r: &Registry| names(r).into_iter().map(|(n, _)| n).collect::<Vec<_>>();
        let host = Registry::load_for_project(&env, &root).unwrap();
        assert!(list(&host).is_empty());
        let file = project_registry_path(&config.join("cortex"), &root).unwrap();
        write(
            &file,
            json!({"version":1,"servers":{},"overrides":{"kling":true}}),
        );
        // The host's start-up snapshot is stale; the session start re-reads the files.
        assert!(list(&host).is_empty());
        assert_eq!(list(&host.reloaded().unwrap().unwrap()), ["kling"]);
        write(&file, json!({"servers":[]}));
        assert!(host.reloaded().is_err());
        assert!(Registry::default().reloaded().unwrap().is_none());
        std::fs::remove_dir_all(&base).unwrap();
    }
    #[test]
    fn containment_is_explicit_with_a_contained_default() {
        let server = json!({"command":"/bin/true","allowed_tools":["read"]});
        let parse = |raw: Value| Registry::parse(Some(&raw), "/nonexistent".into());
        let modes = |raw: Value| {
            let r = parse(raw).unwrap();
            r.servers
                .iter()
                .map(|s| (s.name.clone(), s.containment))
                .collect::<Vec<_>>()
        };
        // Absent everywhere: contained, unchanged for every existing registry.
        assert_eq!(
            modes(json!({"servers":{"a":server}})),
            [("a".into(), Mode::Contained)]
        );
        let mut none = server.clone();
        none["containment"] = json!("none");
        let mut contained = server.clone();
        contained["containment"] = json!("contained");
        assert_eq!(
            modes(json!({"servers":{"a":none,"b":server}})),
            [
                ("a".into(), Mode::Uncontained),
                ("b".into(), Mode::Contained)
            ]
        );
        // The registry default applies to entries without their own value only.
        assert_eq!(
            modes(json!({"containment":"none","servers":{"a":server,"b":contained}})),
            [
                ("a".into(), Mode::Uncontained),
                ("b".into(), Mode::Contained)
            ]
        );
        assert_eq!(
            modes(json!({"containment":"contained","servers":{"a":server}})),
            [("a".into(), Mode::Contained)]
        );
        for value in [
            json!("off"),
            json!("None"),
            json!(""),
            json!(true),
            json!(false),
            json!(null),
            json!(["none"]),
        ] {
            let mut bad = server.clone();
            bad["containment"] = value.clone();
            assert_eq!(
                parse(json!({"servers":{"a":bad}})).err().map(|e| e.code()),
                Some("invalid_mcp_registry"),
                "{value}"
            );
            assert_eq!(
                parse(json!({"containment":value,"servers":{"a":server}}))
                    .err()
                    .map(|e| e.code()),
                Some("invalid_mcp_registry"),
                "{value}"
            );
        }
    }
    #[test]
    fn restricted_playwright_uses_only_packaged_browser_for_execution_workers() {
        let raw = json!({"servers":builtin_specs(Path::new("/opt/engines"))});
        let mut registry = Registry::parse(Some(&raw), PathBuf::new()).unwrap();
        let mut channel = worker();
        channel.profile = Some("worker-general".into());
        // Even a byte-identical owner entry must not stand in for the bundle.
        assert!(registry.for_route(&channel, true).servers.is_empty());
        for server in &mut registry.servers {
            server.built_in = true;
        }
        for profile in ["worker-general", "worker-explorer"] {
            channel.profile = Some(profile.into());
            let route = registry.for_route(&channel, true);
            assert_eq!(route.servers.len(), 1);
            let browser = &route.servers[0];
            assert_eq!(browser.name, "playwright");
            assert!(browser.writes.is_empty());
            assert!(browser.args.iter().any(|a| a == "--isolated"));
            assert!(browser.args.iter().any(|a| a == "--ignore-roots"));
            assert!(browser.args.iter().any(|a| a == "--block-service-workers"));
            assert!(browser
                .args
                .windows(2)
                .any(|pair| pair == ["--allowed-origins", LOCAL_ORIGINS]));
            let grants = browser
                .eligible_grants(&channel, EngineKind::Codex)
                .unwrap();
            assert_eq!(grants.allowed_tools, grants.read_only_tools);
            for name in [
                "browser_navigate",
                "browser_snapshot",
                "browser_take_screenshot",
            ] {
                assert!(grants.allowed_tools.contains(name));
            }
            for name in [
                "browser_file_upload",
                "browser_run_code_unsafe",
                "browser_evaluate",
            ] {
                assert!(!grants.allowed_tools.contains(name));
            }
        }
        // An ordinary explorer keeps its existing read-only index grant.
        let ordinary = registry.for_route(&channel, false);
        assert_eq!(ordinary.servers.len(), 2);
        for server in &ordinary.servers {
            let grants = server.eligible_grants(&channel, EngineKind::Codex).unwrap();
            assert!(grants.allowed_tools.is_subset(&grants.read_only_tools));
        }
        for (role, profile, stage) in [
            ("worker", "worker-general", "review"),
            ("worker", "worker-code-reviewer", "execution"),
            ("worker", "worker-senior-consultant", "execution"),
            ("coordinator", "worker-general", "execution"),
        ] {
            channel.role = role.into();
            channel.profile = Some(profile.into());
            channel.stage = Some(stage.into());
            for restricted in [true, false] {
                assert!(registry
                    .for_route(&channel, restricted)
                    .servers
                    .iter()
                    .all(|s| s.name != "playwright"));
            }
        }
    }

    fn worker() -> Channel {
        Channel {
            task: "t".into(),
            attempt: "a".into(),
            owner_epoch: 1,
            principal: "p".into(),
            role: "worker".into(),
            profile: Some("worker-backend-dev".into()),
            stage: Some("execution".into()),
        }
    }
    #[test]
    fn planning_grants_respect_registry_engine_role_and_checkout() {
        let registry = Registry::parse(
            Some(&json!({"servers":{
                "worker-server":{"command":"/bin/true","engines":["opencode"],
                    "roles":["worker"],"allowed_tools":["read"]},
                "owner-lookup":{"command":"/bin/true","roles":["coordinator"],
                    "allowed_tools":["lookup"],"read_only_tools":["lookup"]}
            }})),
            "/nonexistent".into(),
        )
        .unwrap();
        let coordinator = Channel {
            role: "coordinator".into(),
            profile: None,
            stage: None,
            ..worker()
        };
        let menu = registry.planning_grants(&coordinator);
        assert_eq!(
            menu["worker-general"]["ordinary"],
            json!([{"server":"worker-server","engines":["opencode"],"tools":["read"]}])
        );
        assert_eq!(menu["worker-general"]["linked_checkout_or_read_only"], json!([]));
        assert_eq!(menu["worker-explorer"]["linked_checkout_or_read_only"], json!([]));
        assert_eq!(menu["worker-general"]["profile_read_only"], false);
        assert_eq!(menu["worker-explorer"]["profile_read_only"], true);
        assert!(menu.get("worker-code-reviewer").is_none());
    }

    fn scratch(name: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "native-mcp-{name}-{}-{}",
            std::process::id(),
            crate::native_effects::identity().unwrap()
        ));
        std::fs::create_dir_all(base.join("project/src")).unwrap();
        std::fs::create_dir_all(base.join("runtime")).unwrap();
        std::fs::write(base.join("project/src/file"), "x").unwrap();
        base
    }
    struct IndexTestPort(Channel);
    impl ExternalCore for IndexTestPort {
        fn authorize<'a>(
            &'a self,
            _: &'a Credentials,
            _: &'a str,
        ) -> cortex_engine::FutureResult<'a, Channel> {
            Box::pin(async { Ok(self.0.clone()) })
        }
        fn reserve<'a>(
            &'a self,
            _: &'a Credentials,
            _: &'a Channel,
            _: &'a str,
            _: Value,
            _: String,
        ) -> cortex_engine::FutureResult<'a, cortex_engine::external::Reservation> {
            Box::pin(async { Ok(cortex_engine::external::Reservation::Dispatch) })
        }
        fn complete<'a>(
            &'a self,
            _: &'a Credentials,
            _: &'a str,
            _: Value,
            _: Value,
        ) -> cortex_engine::FutureResult<'a, ()> {
            Box::pin(async { Ok(()) })
        }
    }

    /// Exercise the pinned binary under the real bundled launch policy.
    #[tokio::test]
    #[ignore = "requires the bundled codebase-memory-mcp binary and Landlock"]
    async fn pinned_index_private_inputs_preserve_publication() {
        use cortex_engine::broker::Handler;

        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let base = Cleanup(scratch("index-private-inputs"));
        let root = base.0.join("project");
        let home = base.0.join("home");
        std::fs::create_dir(&home).unwrap();
        // Keep this untracked and deliberately not ignored by the repository.
        // Its contents must never enter the graph (even though the source should).
        let private = "src/.credentials.json";
        let fixture = r#"{"cortex_index_private_fixture":"not a real credential"}"#;
        std::fs::write(root.join(private), fixture).unwrap();
        std::fs::write(
            root.join("src/lib.rs"),
            "pub fn cortex_index_public_fixture() {}\n",
        )
        .unwrap();
        let git = |args: &[&str]| {
            assert!(
                std::process::Command::new("/usr/bin/git")
                    .env_clear()
                    .env("HOME", &home)
                    .current_dir(&root)
                    .args(args)
                    .status()
                    .unwrap()
                    .success(),
                "{args:?}"
            );
        };
        git(&["init", "-q"]);
        git(&["add", "src/lib.rs"]);

        let binary = PathBuf::from(std::env::var_os("CORTEX_TEST_BUNDLED_CBM").unwrap());
        let mut specs = builtin_specs(Path::new("/fixture/package/engines"));
        specs["codebase-memory-mcp"]["command"] = json!(binary);
        specs.as_object_mut().unwrap().remove("playwright");
        let mut registry = Registry::parse(Some(&json!({"servers":specs})), home.clone()).unwrap();
        registry.servers[0].built_in = true;
        let server = &registry.servers[0];
        let channel = worker();
        let new_runtime = || {
            let id = crate::native_effects::identity().unwrap();
            let runtime = codebase_memory_runtime(
                &root,
                std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from),
                &format!("cbi-{}", &id[..12]),
            )
            .unwrap();
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&runtime)
                .unwrap();
            Cleanup(runtime)
        };

        // The worker's explicit fast and moderate requests each bootstrap a
        // fresh cache. Neither relies on automatic preparation having run.
        for mode in ["fast", "moderate"] {
            let runtime = new_runtime();
            let (launch, sandbox) = registry
                .prepare(server, binary.clone(), &channel, &root, &[], &runtime.0)
                .unwrap();
            let log = open_code_index_log(&runtime.0);
            let proxy = ExternalProxy::launch_contained(
                launch,
                Credentials::new(
                    "ch_0123456789ab".into(),
                    root.clone(),
                    "fixture-credentials-0001".into(),
                )
                .unwrap(),
                Arc::new(IndexTestPort(channel.clone())),
                server.grants(),
                Arc::new(sandbox.unwrap()),
            )
            .await
            .unwrap()
            .with_code_index_log(log);
            let proxy = Arc::new(proxy);
            let ask = |id, name, arguments| {
                json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
                "params":{"name":name,"arguments":arguments}})
            };
            let index = |id| {
                ask(
                    id,
                    "index_repository",
                    json!({"repo_path":root,"mode":mode,"persistence":false}),
                )
            };
            let query = |id, project: &str, pattern: &str| {
                ask(
                    id,
                    "search_graph",
                    json!({"project":project,"name_pattern":pattern}),
                )
            };
            let actions = async {
                proxy
                    .handle(
                        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
                            "protocolVersion":"2025-06-18","capabilities":{},
                            "clientInfo":{"name":"fixture","version":"1"}
                        }}),
                    )
                    .await
                    .unwrap();
                proxy
                    .handle(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
                    .await
                    .unwrap();
                proxy
                    .handle(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}))
                    .await
                    .unwrap();
                let indexed = proxy.handle(index(3)).await.unwrap().unwrap();
                let indexed = code_payload(&indexed["result"]).expect("explicit index succeeded");
                assert_eq!(indexed["status"], "indexed");
                let project = indexed["project"].as_str().unwrap();
                let task = "pinned-index";
                crate::native_code_intel::register_session(task, mode, &proxy, &root, project, 2);
                assert_eq!(
                    crate::native_code_intel::index_coverage(task, mode, &root),
                    2
                );
                assert_eq!(
                    crate::native_code_intel::index_coverage(task, "other", &root),
                    0
                );
                assert_eq!(
                    crate::native_code_intel::index_coverage(task, mode, &home),
                    0
                );
                let hit = proxy
                    .handle(query(4, project, "^cortex_index_public_fixture$"))
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(hit["result"]["isError"], false);
                assert!(hit["result"]
                    .to_string()
                    .contains("cortex_index_public_fixture"));
                let hidden = proxy
                    .handle(query(5, project, "^cortex_index_private_fixture$"))
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(hidden["result"]["isError"], false);
                assert!(!hidden["result"]
                    .to_string()
                    .contains("src/.credentials.json"));

                // The pinned indexer's project-local negation overrides the
                // global ignore, but not the Landlock read denial.
                std::fs::write(root.join(".cbmignore"), "!src/.credentials.json\n").unwrap();
                let aborted = proxy.handle(index(6)).await.unwrap().unwrap();
                let failure = &aborted["result"]["structuredContent"];
                assert_eq!(failure["status"], "index_refresh_aborted", "{failure}");
                assert_eq!(failure["stage"], "before_publication");
                assert_eq!(failure["cause"], "semantic_manifest_failed", "{failure}");
                assert_eq!(failure["previous_index_available"], true);
                let refreshed = proxy
                    .runtime_call(
                        "index_repository",
                        json!({"repo_path":root,"mode":mode,"persistence":false}),
                        Duration::from_secs(10),
                    )
                    .await;
                assert_eq!(
                    runtime_index_project(refreshed),
                    Err("code_index_semantic_manifest_failed_before_publication")
                );
                let graph = proxy
                    .handle(query(7, project, "^cortex_index_public_fixture$"))
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(graph["result"]["isError"], false);
                assert!(graph["result"]
                    .to_string()
                    .contains("cortex_index_public_fixture"));
                std::fs::remove_file(root.join(".cbmignore")).unwrap();
            };
            let result = tokio::time::timeout(Duration::from_secs(30), actions).await;
            Arc::try_unwrap(proxy)
                .ok()
                .unwrap()
                .shutdown()
                .await
                .unwrap();
            result.expect("bounded explicit index exchange");
        }

        // Cold automatic failure has no prior graph. Its bounded cause is what
        // record_offered puts on NATIVE_CODE_INDEX and the capsule reads back.
        std::fs::write(root.join(".cbmignore"), "!src/.credentials.json\n").unwrap();
        let runtime = new_runtime();
        let (launch, sandbox) = registry
            .prepare(server, binary, &channel, &root, &[], &runtime.0)
            .unwrap();
        let log = open_code_index_log(&runtime.0);
        let failed = prepare_code_index(&launch, Arc::new(sandbox.unwrap()), log.as_ref()).await;
        assert_eq!(
            failed,
            Err("code_index_semantic_manifest_failed_before_publication")
        );
        let index = attachment(Some(failed)).code_index().unwrap();
        assert_eq!(index["state"], "unavailable");
        assert_eq!(index["stage"], "before_publication");
        assert_eq!(index["cause"], "semantic_manifest_failed");
        assert!(!index.to_string().contains(".credentials.json"));
        assert_eq!(
            std::fs::read_to_string(root.join(private)).unwrap(),
            fixture
        );
        assert!(!root.join(".codebase-memory").exists());
    }

    /// Run with the staged package executable, not an owner installation or account.
    #[tokio::test]
    #[ignore = "requires the bundled codebase-memory-mcp binary and Landlock"]
    async fn runtime_code_intel_names_the_changed_symbol_and_its_callers_inside_containment() {
        struct Scratch(PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let base = Scratch(scratch("code-intel"));
        let root = base.0.join("project");
        let home = base.0.join("home");
        std::fs::create_dir(&home).unwrap();
        std::fs::write(
            root.join("src/lib.rs"),
            "pub fn helper(x: i32) -> i32 { x + 1 }\npub fn caller_a() -> i32 { helper(1) }\n\
             pub fn caller_b() -> i32 { helper(2) }\n",
        )
        .unwrap();
        let git = |args: &[&str]| {
            assert!(std::process::Command::new("/usr/bin/git")
                .env_clear()
                .env("HOME", &home)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .current_dir(&root)
                .status()
                .unwrap()
                .success());
        };
        git(&["init", "-q"]);
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "base"]);
        let head = String::from_utf8(
            std::process::Command::new("/usr/bin/git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&root)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        std::fs::write(
            root.join("src/lib.rs"),
            "pub fn helper(x: i32) -> i32 { x + 7 }\npub fn caller_a() -> i32 { helper(1) }\n\
             pub fn caller_b() -> i32 { helper(2) }\n",
        )
        .unwrap();
        let binary =
            PathBuf::from(std::env::var_os("CORTEX_TEST_BUNDLED_CBM").expect("staged CBM path"));
        let mut specs = builtin_specs(Path::new("/fixture/package/engines"));
        specs["codebase-memory-mcp"]["command"] = json!(binary);
        specs.as_object_mut().unwrap().remove("playwright");
        let mut registry = Registry::parse(Some(&json!({"servers": specs})), home).unwrap();
        registry.servers[0].built_in = true;
        let facts =
            crate::native_code_intel::facts(&registry, &root, Some(head.trim()), true, true).await;
        let affected = facts
            .affected
            .unwrap_or_else(|| panic!("skipped: {:?}", facts.skipped));
        let lines = affected["lines"].as_array().unwrap();
        assert_eq!(lines.len(), 1, "{affected}");
        let line = lines[0].as_str().unwrap();
        assert!(
            line.contains("helper") && line.contains("caller_a") && line.contains("caller_b"),
            "{line}"
        );
        assert!(line.starts_with("low "), "{line}");
        // The pinned server selects no tests without coverage data: no hint, and a reason.
        assert!(facts.tests.is_none());
        assert_eq!(
            facts.skipped,
            [("test_impact_hint", "test_selection_unavailable")]
        );
        // The session's private runtime is gone and the checkout holds no index files.
        assert!(!root.join(".codebase-memory").exists());
    }

    /// Run with the staged package executable, not an owner installation or account.
    #[tokio::test]
    #[ignore = "requires the bundled codebase-memory-mcp binary and Landlock"]
    async fn search_code_still_needs_the_host_temp_so_it_stays_ungranted() {
        struct Scratch(PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let listing = || {
            let mut names: Vec<_> = ["/tmp", "/var/tmp"]
                .iter()
                .flat_map(|d| std::fs::read_dir(d).into_iter().flatten().flatten())
                .map(|e| e.path())
                .collect();
            names.sort();
            names
        };
        let base = Scratch(scratch("search-code"));
        let root = base.0.join("project");
        let home = base.0.join("home");
        std::fs::create_dir(&home).unwrap();
        std::fs::write(
            root.join("src/lib.rs"),
            "pub fn cortex_search_fixture() {}\n",
        )
        .unwrap();
        let binary =
            PathBuf::from(std::env::var_os("CORTEX_TEST_BUNDLED_CBM").expect("staged CBM path"));
        let mut specs = builtin_specs(Path::new("/fixture/package/engines"));
        specs["codebase-memory-mcp"]["command"] = json!(binary);
        specs.as_object_mut().unwrap().remove("playwright");
        let mut registry = Registry::parse(Some(&json!({"servers": specs})), home).unwrap();
        registry.servers[0].built_in = true;
        let before = listing();
        let (_, results) = registry
            .code_intel(
                &root,
                vec![("search_code", json!({"pattern":"cortex_search_fixture"}))],
                Duration::from_secs(60),
            )
            .await
            .expect("contained session");
        // The server needs a scratch file outside its runtime directory (CBM 0.12.1 and
        // 0.13.0 alike), which containment refuses. While this holds search_code stays
        // out of the grants; when it starts working contained, grant it and flip this.
        assert_eq!(results[0]["isError"], true, "{}", results[0]);
        assert!(
            results[0].to_string().contains("cannot create temp file"),
            "{}",
            results[0]
        );
        assert_eq!(
            listing(),
            before,
            "search_code wrote to the host's system temp"
        );
    }

    /// Run with the staged package executable, not an owner installation or account.
    #[tokio::test]
    #[ignore = "requires the bundled codebase-memory-mcp binary and Landlock"]
    async fn cold_read_only_review_resolves_a_checkout_symbol() {
        use cortex_engine::broker::Handler;

        fn reviewer() -> Channel {
            Channel {
                profile: Some("worker-code-reviewer".into()),
                stage: Some("review".into()),
                ..worker()
            }
        }
        struct Scratch(PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let base = Scratch(scratch("cold-index"));
        let root = base.0.join("project");
        let home = base.0.join("home");
        std::fs::create_dir(&home).unwrap();
        let source = root.join("src/lib.rs");
        let body = "pub fn cortex_cold_review_fixture() {}\n";
        std::fs::write(&source, body).unwrap();
        std::fs::write(
            root.join("src/.credentials.json"),
            r#"{"private_fixture":true}"#,
        )
        .unwrap();
        for args in [&["init", "-q"][..], &["add", "src/lib.rs"][..]] {
            assert!(std::process::Command::new("/usr/bin/git")
                .env_clear()
                .env("HOME", &home)
                .current_dir(&root)
                .args(args)
                .status()
                .unwrap()
                .success());
        }

        let binary =
            PathBuf::from(std::env::var_os("CORTEX_TEST_BUNDLED_CBM").expect("staged CBM path"));
        let mut specs = builtin_specs(Path::new("/fixture/package/engines"));
        specs["codebase-memory-mcp"]["command"] = json!(binary);
        specs.as_object_mut().unwrap().remove("playwright");
        let mut registry = Registry::parse(Some(&json!({"servers": specs})), home).unwrap();
        let server = &mut registry.servers[0];
        server.built_in = true;
        let mut grants = server.grants();
        let channel = reviewer();
        grants.narrow(&channel).unwrap();
        let credentials = || {
            Credentials::new(
                "ch_0123456789ab".into(),
                root.clone(),
                "fixture-credentials-0001".into(),
            )
        };
        // Recreate the vendor endpoint failure under the same runtime environment
        // and Landlock policy, bypassing only the corrected parent selection.
        let overlong = base.0.join("runtime");
        let uid = unsafe { libc::geteuid() };
        assert!(overlong.as_os_str().len() > codebase_memory_runtime_budget(uid));
        let (launch, sandbox) = registry
            .prepare(
                &registry.servers[0],
                binary,
                &channel,
                &root,
                &[],
                &overlong,
            )
            .unwrap();
        let bad = ExternalProxy::launch_contained(
            launch,
            credentials().unwrap(),
            Arc::new(IndexTestPort(channel.clone())),
            registry.servers[0].grants(),
            Arc::new(sandbox.unwrap()),
        )
        .await
        .expect("overlong fixture must reach the server child");
        let refused = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if bad.exited() {
                    if let Some(detail) = bad.stderr_line() {
                        break detail;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        bad.shutdown().await.unwrap();
        assert_eq!(
            refused.expect("overlong server did not exit with a startup diagnostic"),
            "codebase-memory-mcp: secure daemon endpoint could not be created"
        );
        let rendezvous = overlong.join(format!("cbm-daemon-{uid}"));
        assert!(rendezvous.is_dir(), "the private directory was created");
        assert_eq!(std::fs::read_dir(rendezvous).unwrap().count(), 0);

        let mut attachments = Vec::new();
        let result = registry
            .attach_one(
                &registry.servers[0],
                grants,
                &channel,
                &root,
                &[],
                &root,
                Path::new("/usr/bin/true"),
                &credentials,
                Arc::new(IndexTestPort(channel.clone())),
                &mut attachments,
            )
            .await;
        if let Err(reason) = result {
            if let Some(attachment) = attachments.pop() {
                attachment.shutdown().await.unwrap();
            }
            let xdg = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
            panic!(
                "cold read-only index not attached: {reason} (XDG parent bytes: {:?}; eligible: {})",
                xdg.as_deref().map(|p| p.as_os_str().len()),
                xdg.is_some_and(|p| private_runtime_parent(&p, uid))
            );
        }
        let attachment = attachments.pop().expect("successful attachment");
        let runtime = attachment.runtime.clone();
        assert!(runtime.as_os_str().len() <= codebase_memory_runtime_budget(uid));
        assert_eq!(
            attachment.offered().unwrap(),
            json!({"server":"codebase-memory-mcp","tools":11})
        );
        let proxy = attachment.proxy.as_ref().unwrap().clone();
        let ask = |id: u32, method: &str, params: Value| json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        let checked = tokio::time::timeout(Duration::from_secs(20), async {
            proxy
                .handle(ask(
                    1,
                    "initialize",
                    json!({"protocolVersion":"2025-06-18",
                "capabilities": {}, "clientInfo":{"name":"cold-review-fixture","version":"1"}}),
                ))
                .await?;
            proxy
                .handle(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
                .await?;
            let listed = proxy.handle(ask(2, "tools/list", json!({}))).await?;
            let reply = proxy
                .handle(ask(
                    3,
                    "tools/call",
                    json!({"name":"list_projects","arguments":{}}),
                ))
                .await?;
            let rows = reply
                .as_ref()
                .and_then(|x| x["result"]["content"][0]["text"].as_str())
                .ok_or(Error::Protocol)?;
            // The pinned server uses a text table for the default list_projects response.
            let projects = rows
                .lines()
                .filter_map(|line| {
                    let mut columns = line.split_whitespace();
                    let project = columns.next()?;
                    (columns.next().map(Path::new) == Some(root.as_path())).then_some(project)
                })
                .collect::<Vec<_>>();
            if projects.len() != 1 {
                return Err(Error::Protocol);
            }
            let query = proxy
                .handle(ask(
                    4,
                    "tools/call",
                    json!({"name":"search_graph","arguments":{
                        "project":projects[0],"name_pattern":"^cortex_cold_review_fixture$"
                    }}),
                ))
                .await?;
            // The server dies mid-session: the next call restarts it and still succeeds.
            proxy.terminate_server();
            while !proxy.exited() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let after = proxy
                .handle(ask(
                    5,
                    "tools/call",
                    json!({"name":"search_graph","arguments":{
                        "project":projects[0],"name_pattern":"^cortex_cold_review_fixture$"
                    }}),
                ))
                .await?;
            if after.as_ref().map(|r| &r["result"]["isError"]) == Some(&json!(true))
                || after.is_none()
            {
                return Err(Error::Protocol);
            }
            Ok::<_, Error>((listed, query))
        })
        .await;
        drop(proxy);
        attachment.shutdown().await.unwrap();
        // A failed index never withholds the tool: it is attached and offered all the same.
        FAIL_INDEX.store(true, std::sync::atomic::Ordering::SeqCst);
        let mut unindexed = Vec::new();
        let mut grants = registry.servers[0].grants();
        grants.narrow(&channel).unwrap();
        let outcome = registry
            .attach_one(
                &registry.servers[0],
                grants,
                &channel,
                &root,
                &[],
                &root,
                Path::new("/usr/bin/true"),
                &credentials,
                Arc::new(IndexTestPort(channel.clone())),
                &mut unindexed,
            )
            .await;
        FAIL_INDEX.store(false, std::sync::atomic::Ordering::SeqCst);
        outcome.expect("a failed index must not withhold the server");
        let unindexed = unindexed.pop().unwrap();
        assert_eq!(unindexed.code_index().unwrap()["state"], "unavailable");
        assert_eq!(
            unindexed.offered().unwrap()["server"],
            "codebase-memory-mcp"
        );
        unindexed.shutdown().await.unwrap();
        let (listed, query) = checked
            .expect("cold review exchange timed out")
            .expect("cold review MCP exchange failed");
        let listed = listed.unwrap();
        assert!(listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| { t["name"] != "index_repository" && t["name"] != "search_code" }));
        let query = query.unwrap();
        assert_ne!(query["result"]["isError"], true);
        let rows = query["result"]["content"][0]["text"].as_str().unwrap();
        let matches = rows
            .lines()
            .filter(|line| {
                let mut columns = line.split_whitespace();
                columns
                    .next()
                    .is_some_and(|name| name.ends_with(".cortex_cold_review_fixture"))
                    && columns.next() == Some("Function")
                    && columns.next() == Some("src/lib.rs")
            })
            .count();
        assert_eq!(matches, 1, "{rows}");
        assert_eq!(std::fs::read_to_string(source).unwrap(), body);
        assert!(!root.join(".codebase-memory").exists());
        assert!(!runtime.exists());
        println!("Overlong contained endpoint refused before bind; selected endpoint completed MCP discovery and lookup");
    }

    #[test]
    fn uncontained_launch_skips_the_walk_and_uses_the_owner_environment() {
        let base = scratch("uncontained");
        let (root, runtime) = (base.join("project"), base.join("runtime"));
        let home = base.join("home");
        // Grants that a contained launch refuses (protected, missing, inside the
        // project) and a scope: none of them is evaluated for an uncontained server.
        let raw = json!({"containment":"none","servers":{"s":{
            "command":"/bin/true","allowed_tools":["read"],
            "read_paths":[home.join(".ssh"), root.join("src")],
            "write_paths":["/nonexistent/cortex-grant"],
            "runtime_dir_env":["STATE_DIR"],"env":{"TOKEN":"fixture"}}}});
        let mut registry = Registry::parse(Some(&raw), home.clone()).unwrap();
        registry.owner_runtime = Some("/run/user/fixture".into());
        let server = &registry.servers[0];
        let before = crate::native_sandbox::WALKS.with(|w| w.get());
        let (launch, sandbox) = registry
            .prepare(
                server,
                "/usr/bin/true".into(),
                &worker(),
                &root,
                &["src".into(), "../escape".into()],
                &runtime,
            )
            .unwrap();
        assert!(sandbox.is_none());
        assert_eq!(crate::native_sandbox::WALKS.with(|w| w.get()), before);
        let env = &launch.environment;
        assert_eq!(env["HOME"], home.to_str().unwrap());
        let path = format!(
            "/usr/bin:{}/.local/bin:{}/bin:/usr/local/bin:/bin",
            home.display(),
            home.display()
        );
        assert_eq!(env["PATH"], path);
        assert_eq!(env["TOKEN"], "fixture");
        // The owner's runtime directory; the private one is containment-only.
        assert_eq!(env["XDG_RUNTIME_DIR"], "/run/user/fixture");
        assert!(!env.contains_key("TMPDIR") && !env.contains_key("STATE_DIR"));
        assert!(!env.keys().any(|k| k.starts_with("CORTEX_CHANNEL_")));
        assert_eq!(launch.executable, Path::new("/usr/bin/true"));
        assert_eq!(launch.cwd, root);
        std::fs::remove_dir_all(&base).unwrap();
    }
    #[test]
    fn contained_default_still_walks_and_refuses_unsafe_grants() {
        let base = scratch("contained");
        let (root, runtime) = (base.join("project"), base.join("runtime"));
        let raw = json!({"servers":{"s":{"command":"/bin/true","allowed_tools":["read"]}}});
        let registry = Registry::parse(Some(&raw), base.join("home")).unwrap();
        let before = crate::native_sandbox::WALKS.with(|w| w.get());
        let prepared = registry.prepare(
            &registry.servers[0],
            "/usr/bin/true".into(),
            &worker(),
            &root,
            &["src".into()],
            &runtime,
        );
        assert_eq!(crate::native_sandbox::WALKS.with(|w| w.get()), before + 1);
        match prepared {
            Ok((launch, sandbox)) => {
                assert!(sandbox.is_some());
                // The owner's tool search path, as an uncontained server has it.
                assert_eq!(
                    launch.environment["PATH"],
                    owner_path(Path::new("/usr/bin/true"), &base.join("home"))
                );
                assert_eq!(launch.environment["TMPDIR"], runtime.to_str().unwrap());
                assert_eq!(
                    launch.environment["XDG_RUNTIME_DIR"],
                    runtime.to_str().unwrap()
                );
            }
            // A host without Landlock ABI 3 withholds the server; never uncontained.
            Err(reason) => assert_eq!(reason, "containment_unavailable"),
        }
        // A grant inside the project is refused before any walk.
        let raw = json!({"servers":{"s":{"command":"/bin/true","allowed_tools":["read"],
            "read_paths":[root.join("src")]}}});
        let registry = Registry::parse(Some(&raw), base.join("home")).unwrap();
        assert_eq!(
            registry
                .prepare(
                    &registry.servers[0],
                    "/usr/bin/true".into(),
                    &worker(),
                    &root,
                    &[],
                    &runtime
                )
                .err(),
            Some("grant_path_refused")
        );
        std::fs::remove_dir_all(&base).unwrap();
    }
    #[test]
    fn contained_grants_with_symlinks_and_auth_dirs_attach_but_private_state_is_refused() {
        use std::os::unix::fs::symlink;
        let base = scratch("nvm");
        let (root, runtime, home) = (
            base.join("project"),
            base.join("runtime"),
            base.join("home"),
        );
        // An NVM-like install: symlinked bin entries, node_modules/.bin links, dotfiles.
        let node = home.join(".nvm/versions/node/v1");
        std::fs::create_dir_all(node.join("bin")).unwrap();
        std::fs::create_dir_all(node.join("lib/node_modules/npm/bin")).unwrap();
        std::fs::create_dir_all(node.join("lib/node_modules/mcp-remote/node_modules/.bin"))
            .unwrap();
        std::fs::write(node.join("lib/node_modules/npm/bin/npm-cli.js"), "x").unwrap();
        std::fs::write(node.join("lib/node_modules/npm/.npmrc"), "x").unwrap();
        symlink(
            "../lib/node_modules/npm/bin/npm-cli.js",
            node.join("bin/npm"),
        )
        .unwrap();
        symlink(
            "/nonexistent/outside",
            node.join("lib/node_modules/mcp-remote/node_modules/.bin/x"),
        )
        .unwrap();
        let kling = home.join(".local/share/cortex/mcp/kling");
        std::fs::create_dir_all(kling.join("auth")).unwrap();
        std::fs::create_dir_all(kling.join("npm-cache")).unwrap();
        std::fs::write(kling.join("auth/credentials"), "x").unwrap();
        let decide = |reads: Vec<PathBuf>, writes: Vec<PathBuf>| {
            let raw = json!({"servers":{"s":{"command":"/bin/true","allowed_tools":["read"],
                "read_paths":reads,"write_paths":writes,"network":true}}});
            let registry = Registry::parse(Some(&raw), home.clone()).unwrap();
            registry
                .prepare(
                    &registry.servers[0],
                    "/usr/bin/true".into(),
                    &worker(),
                    &root,
                    &[],
                    &runtime,
                )
                .map(|_| ())
                .err()
        };
        // Attached, or withheld only because this host lacks Landlock.
        let ok = decide(vec![node.clone()], vec![kling.clone()]);
        assert!(
            matches!(ok, None | Some("containment_unavailable")),
            "{ok:?}"
        );
        // Private state is still refused.
        std::fs::create_dir_all(home.join("proj/.cortex")).unwrap();
        for bad in [
            home.join("proj"),
            home.join(".config/cortex"),
            home.clone(),
            home.join(".local/share"),
        ] {
            std::fs::create_dir_all(&bad).unwrap();
            assert_eq!(
                decide(vec![bad.clone()], vec![]),
                Some("protected_path_refused"),
                "{bad:?}"
            );
        }
        assert_eq!(
            decide(vec![home.join("proj/.cortex")], vec![]),
            Some("grant_path_refused")
        );
        assert_eq!(
            decide(vec![root.clone()], vec![]),
            Some("grant_path_refused")
        );
        std::fs::remove_dir_all(&base).unwrap();
    }
    /// Owner dry-check, never in the default suite: loads the owner's real registry
    /// read-only (`CORTEX_OWNER_MCP_PROBE_HOME=<owner home>`) and prints, per server,
    /// the attach/withhold decision of the contained path. Nothing is launched.
    #[test]
    #[ignore = "owner dry-check: reads the owner's registry, launches nothing"]
    fn owner_registry_decision() {
        let home = PathBuf::from(std::env::var("CORTEX_OWNER_MCP_PROBE_HOME").expect("owner home"));
        let env = RouteEnvironment {
            config: home.join(".config"),
            state: home.join(".local/state"),
            home,
            routing_override: None,
        };
        let registry = Registry::load(&env).unwrap();
        let base = scratch("owner-decision");
        for server in &registry.servers {
            let decision = match resolve(&server.command) {
                Err(_) => Err("executable_unavailable"),
                Ok(executable) => registry
                    .prepare(
                        server,
                        executable,
                        &worker(),
                        &base.join("project"),
                        &[],
                        &base.join("runtime"),
                    )
                    .map(|_| ()),
            };
            println!(
                "decision server={} containment={:?} -> {}",
                server.name,
                server.containment,
                decision.map_or_else(|r| format!("withhold {r}"), |()| "attach".into())
            );
        }
        std::fs::remove_dir_all(&base).unwrap();
    }
    /// Owner-run probe, never part of the default suite: loads the owner's real
    /// registry read-only through this loader and runs one configured server
    /// through the uncontained launch path (`initialize` and `tools/list` only).
    /// `CORTEX_OWNER_MCP_PROBE=<server>`, `CORTEX_OWNER_MCP_PROBE_ROOT=<project>` and
    /// `CORTEX_OWNER_MCP_PROBE_HOME=<owner home>` and `CORTEX_OWNER_MCP_PROBE_RUNTIME`
    /// (the owner's XDG_RUNTIME_DIR): test processes get a private HOME and XDG tree.
    #[tokio::test]
    #[ignore = "owner probe: reads the owner's registry and runs a real server"]
    async fn owner_registry_probe() {
        struct Port;
        impl ExternalCore for Port {
            fn authorize<'a>(
                &'a self,
                _: &'a Credentials,
                _: &'a str,
            ) -> cortex_engine::FutureResult<'a, Channel> {
                Box::pin(async { Ok(worker()) })
            }
            fn reserve<'a>(
                &'a self,
                _: &'a Credentials,
                _: &'a Channel,
                _: &'a str,
                _: Value,
                _: String,
            ) -> cortex_engine::FutureResult<'a, cortex_engine::external::Reservation> {
                Box::pin(async { Err(Error::Forbidden) })
            }
            fn complete<'a>(
                &'a self,
                _: &'a Credentials,
                _: &'a str,
                _: Value,
                _: Value,
            ) -> cortex_engine::FutureResult<'a, ()> {
                Box::pin(async { Err(Error::Forbidden) })
            }
        }
        use cortex_engine::broker::Handler;
        let name = std::env::var("CORTEX_OWNER_MCP_PROBE").expect("server name");
        let root = PathBuf::from(std::env::var("CORTEX_OWNER_MCP_PROBE_ROOT").expect("project"));
        let home = PathBuf::from(std::env::var("CORTEX_OWNER_MCP_PROBE_HOME").expect("owner home"));
        let env = RouteEnvironment {
            config: home.join(".config"),
            state: home.join(".local/state"),
            home,
            routing_override: None,
        };
        let view = crate::config_read_model::ConfigurationReader::new(env.clone())
            .unwrap()
            .mcp_management()
            .unwrap();
        let mut registry = Registry::load(&env).unwrap();
        // The owner's runtime directory, as the service process would pass it.
        registry.owner_runtime =
            std::env::var_os("CORTEX_OWNER_MCP_PROBE_RUNTIME").map(PathBuf::from);
        println!(
            "registry default={} servers={:?} management_valid={:?}",
            view["containment"],
            registry
                .servers
                .iter()
                .map(|s| (s.name.as_str(), s.containment))
                .collect::<Vec<_>>(),
            view["servers"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| (s["name"].as_str().unwrap(), s["valid"] == true))
                .collect::<Vec<_>>()
        );
        let server = registry.servers.iter().find(|s| s.name == name).unwrap();
        let base = scratch("owner-probe");
        let runtime = base.join("runtime");
        // As in attach_one: a private 0700 runtime directory.
        use std::os::unix::fs::PermissionsExt;
        for p in [&base, &runtime] {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let executable = resolve(&server.command).unwrap();
        let walks = crate::native_sandbox::WALKS.with(|w| w.get());
        let started = std::time::Instant::now();
        let (launch, sandbox) = registry
            .prepare(
                server,
                executable.clone(),
                &worker(),
                &root,
                &["src".into()],
                &runtime,
            )
            .unwrap();
        let uncontained_prepare = started.elapsed();
        assert!(sandbox.is_none());
        assert_eq!(crate::native_sandbox::WALKS.with(|w| w.get()), walks);
        let started = std::time::Instant::now();
        let proxy = ExternalProxy::launch(
            launch,
            Credentials::new(
                "ch_0123456789ab".into(),
                root.clone(),
                "owner-probe-fixture-0001".into(),
            )
            .unwrap(),
            Arc::new(Port),
            server.grants(),
        )
        .await
        .unwrap();
        let init = proxy
            .handle(
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
                "protocolVersion":"2025-06-18","capabilities":{},
                "clientInfo":{"name":"cortex-owner-probe","version":"1.0.6"}}}),
            )
            .await
            .unwrap()
            .unwrap();
        proxy
            .handle(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .await
            .unwrap();
        let list = proxy
            .handle(json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}))
            .await
            .unwrap()
            .unwrap();
        let handshake = started.elapsed();
        let tools: Vec<_> = list["result"]["tools"]
            .as_array()
            .unwrap_or_else(|| panic!("tools/list failed: {}", list["error"]))
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_owned())
            .collect();
        println!(
            "server={name} protocol={} serverInfo.name={} granted_tools_listed={} {:?} uncontained_prepare={:?} launch+handshake={:?}",
            init["result"]["protocolVersion"],
            init["result"]["serverInfo"]["name"],
            tools.len(),
            tools,
            uncontained_prepare,
            handshake
        );
        assert!(!tools.is_empty());
        proxy.shutdown().await.unwrap();
        // The cost the opt-out removes: the same server prepared contained.
        let mut contained = server.clone();
        contained.containment = Mode::Contained;
        let started = std::time::Instant::now();
        let walked = registry.prepare(
            &contained,
            executable,
            &worker(),
            &root,
            &["src".into()],
            &runtime,
        );
        println!(
            "contained prepare (per-file walk) of {}: {:?}, outcome={}",
            root.display(),
            started.elapsed(),
            match &walked {
                Ok(_) => "prepared",
                Err(reason) => reason,
            }
        );
        std::fs::remove_dir_all(&base).unwrap();
    }
    /// Owner-run contained probe, never in the default suite: launches one real
    /// registry server inside its prepared containment, captures its stderr and
    /// sends `initialize` and `tools/list` only (never a tool call). Prints the
    /// argv, environment names (never values) and the server's stderr.
    /// Same variables as `owner_registry_probe`.
    #[test]
    #[ignore = "owner probe: reads the owner's registry and runs a real contained server"]
    fn owner_contained_probe() {
        use std::io::{BufRead, Read, Write};
        use std::os::unix::{fs::PermissionsExt, process::CommandExt};
        let name = std::env::var("CORTEX_OWNER_MCP_PROBE").expect("server name");
        let root = PathBuf::from(std::env::var("CORTEX_OWNER_MCP_PROBE_ROOT").expect("project"));
        let home = PathBuf::from(std::env::var("CORTEX_OWNER_MCP_PROBE_HOME").expect("owner home"));
        let env = RouteEnvironment {
            config: home.join(".config"),
            state: home.join(".local/state"),
            home,
            routing_override: None,
        };
        let mut registry = Registry::load(&env).unwrap();
        // A project registry file (`CORTEX_OWNER_MCP_PROBE_PROJECT_REGISTRY`), read only.
        if let Some(file) = std::env::var_os("CORTEX_OWNER_MCP_PROBE_PROJECT_REGISTRY") {
            let raw: Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
            registry = registry.with_project(Some(&raw)).unwrap();
        }
        let mut forced = registry
            .servers
            .iter()
            .find(|s| s.name == name)
            .unwrap()
            .clone();
        let open = std::env::var("CORTEX_OWNER_MCP_PROBE_MODE").as_deref() == Ok("none");
        if open {
            forced.containment = Mode::Uncontained;
        }
        let server = &forced;
        let base = scratch("owner-contained");
        let runtime = base.join("runtime");
        for p in [&base, &runtime] {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let (launch, sandbox) = registry
            .prepare(
                server,
                resolve(&server.command).unwrap(),
                &worker(),
                &root,
                &[],
                &runtime,
            )
            .unwrap();
        let sandbox = sandbox.filter(|_| !open);
        println!(
            "argv={:?} env_names={:?} path={}",
            launch.args,
            launch.environment.keys().collect::<Vec<_>>(),
            launch.environment["PATH"]
        );
        let mut command = std::process::Command::new(&launch.executable);
        if let Some(sandbox) = sandbox {
            unsafe { command.pre_exec(move || sandbox.enter()) };
        }
        let mut child = command
            .args(&launch.args)
            .current_dir(&launch.cwd)
            .env_clear()
            .envs(&launch.environment)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let errors = std::thread::spawn(move || {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);
            text
        });
        let (tx, rx) = std::sync::mpsc::channel();
        let mut out = std::io::BufReader::new(child.stdout.take().unwrap());
        std::thread::spawn(move || {
            let mut line = String::new();
            while out.read_line(&mut line).unwrap_or(0) > 0 {
                let _ = tx.send(std::mem::take(&mut line));
            }
        });
        let deadline = std::time::Duration::from_secs(120);
        let mut ask = |request: Value| {
            writeln!(stdin, "{request}").unwrap();
            stdin.flush().unwrap();
            let id = request.get("id").cloned();
            while id.is_some() {
                match rx.recv_timeout(deadline) {
                    Ok(line) => {
                        let v: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
                        if v.get("id") == id.as_ref() {
                            return Some(v);
                        }
                    }
                    Err(_) => return None,
                }
            }
            None
        };
        let init = ask(
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-06-18","capabilities":{},
            "clientInfo":{"name":"cortex-owner-probe","version":"1.0.6"}}}),
        );
        let list = init.as_ref().and_then(|_| {
            ask(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
            ask(json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}))
        });
        let status = child.try_wait().ok().flatten();
        println!(
            "initialize_ok={} serverInfo.name={} tools_listed={:?} exit={status:?}",
            init.is_some(),
            init.as_ref()
                .map_or(Value::Null, |v| v["result"]["serverInfo"]["name"].clone()),
            list.as_ref()
                .and_then(|v| v["result"]["tools"].as_array().map(Vec::len)),
        );
        unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
        let _ = child.kill();
        let _ = child.wait();
        let text = errors.join().unwrap();
        // Stderr of the server (npm/mcp-remote diagnostics); the owner reviews it
        // for secrets before sharing.
        println!(
            "stderr<<\n{}\n>>",
            text.chars().take(4000).collect::<String>()
        );
        std::fs::remove_dir_all(&base).unwrap();
    }
}

/// One enabled server as a sign-in check starts it: no channel and no tool grant.
pub(crate) struct ProbeTarget {
    pub name: String,
    /// Stable identity of the entry (name, command, arguments), never its environment.
    pub fingerprint: String,
    pub launch: ExternalLaunch,
    pub sandbox: Option<Sandbox>,
}
impl Registry {
    /// The enabled servers of this (project-adjusted) registry, prepared exactly as a
    /// session would start them, for the sign-in check. `runtime` is a private scratch
    /// directory the contained servers use as their temporary place.
    pub(crate) fn probe_targets(&self, root: &Path, runtime: &Path) -> Vec<ProbeTarget> {
        let channel = Channel {
            task: "sign-in-check".into(),
            attempt: "sign-in-check".into(),
            owner_epoch: 0,
            principal: "sign-in-check".into(),
            role: "coordinator".into(),
            profile: None,
            stage: None,
        };
        let mut out = Vec::new();
        for server in &self.servers {
            if server.built_in {
                continue; // Packaged tools need no owner account or sign-in.
            }
            if server.containment == Mode::Contained
                && server
                    .reads
                    .iter()
                    .chain(&server.writes)
                    .any(|p| !p.exists())
            {
                continue;
            }
            let Ok(executable) = resolve(&server.command).or_else(|e| match server.containment {
                Mode::Uncontained => owner_resolve(&server.command).ok_or(e),
                Mode::Contained => Err(e),
            }) else {
                continue;
            };
            let Ok((launch, sandbox)) =
                self.prepare(server, executable, &channel, root, &[], runtime)
            else {
                continue;
            };
            let fingerprint = {
                use sha2::{Digest, Sha256};
                let mut h = Sha256::new();
                h.update(server.name.as_bytes());
                h.update([0]);
                h.update(server.command.as_bytes());
                for a in &server.args {
                    h.update([0]);
                    h.update(a.as_bytes());
                }
                format!("{}:{:x}", server.name, h.finalize())[..server.name.len() + 17].to_owned()
            };
            out.push(ProbeTarget {
                name: server.name.clone(),
                fingerprint,
                launch,
                sandbox,
            });
        }
        out
    }
}
impl Attachment {
    /// The server's stderr shows it waits for the owner to sign in.
    pub fn needs_sign_in(&self) -> bool {
        self.proxy.as_ref().is_some_and(|p| p.needs_sign_in())
    }
}
