//! Same-user, Unix-only local service. Cortex alone owns its store and public projections.
#[cfg(not(target_os = "linux"))]
compile_error!("workspace-service requires Linux peer credentials and parent-death supervision");
pub mod config_read_dispatch;
pub mod config_read_model;
pub mod config_refresh;
mod core_host;
#[doc(hidden)]
pub mod dev_extraction;
mod directories;
mod directory_search;
mod github_release_evidence;
#[cfg(test)]
#[path = "../tests/support/hermetic.rs"]
mod hermetic;
pub mod incoming_prompt;
pub mod launch;
#[cfg(test)]
mod lifecycle_authority_tests;
mod local;
mod machine;
mod native_store_policy;
#[cfg(test)]
mod registry_tests;
#[cfg(test)]
mod seeded_native_tests;
mod sidebar;
pub use machine::{settings_api, update_user_defaults};
/// Trusted same-binary maintenance worker, not a socket or model operation.
#[doc(hidden)]
pub async fn maintenance_worker(state: &Path, id: &str) -> io::Result<()> {
    machine::maintenance::worker(state, id)
        .await
        .map_err(|e| io::Error::other(e.code))
}
mod external_job_artifact;
mod native_access;
#[cfg(test)]
mod native_account_fixture;
mod native_activity;
#[doc(hidden)]
pub mod native_askpass;
mod native_attachments;
mod native_batch;
mod native_branch_release;
mod native_build_cache;
mod native_cargo;
mod native_change_set;
mod native_check_selection;
mod native_code_intel;
#[doc(hidden)]
pub mod native_codex_runtime;
#[doc(hidden)]
pub mod native_command_budget;
pub mod native_command_credential;
mod native_command_handles;
mod native_command_live;
mod native_command_sandbox;
mod native_command_scope;
#[doc(hidden)]
pub mod native_command_supervisor;
mod native_commands;
mod native_context_tools;
mod native_controls;
mod native_documents;
mod native_driver;
mod native_early_checks;
mod native_effects;
mod native_engine_policy;
mod native_git_setup;
mod native_history_follow;
mod native_instructions;
pub mod native_mcp;
mod native_npm_verification;
mod native_opencode_permission;
mod native_output_index;
#[cfg(feature = "test-observations")]
mod native_outside_test_gate;
mod native_owner_controls;
mod native_owner_decisions;
mod native_shared_guard;
mod native_shared_verification;
mod native_visual_evidence;
mod native_workflow_dispatch;
mod owner_command_output;
mod owner_edit_diff;
// Owner actions: access a task lacks (a login, a token, sudo), resolved by the owner.
mod native_mcp_signin;
mod native_owner_actions;
mod native_pipeline;
// Environment preflight facts recorded at task start (no model call).
mod native_check_audit;
pub mod native_preflight;
mod native_project;
mod native_project_ops;
mod native_publication_language;
mod native_recovery;
mod native_related;
mod native_release_verification;
mod native_required_progress;
mod native_resources;
mod native_results;
mod native_review_delivery;
mod native_round_trips;
mod native_route_hold;
mod native_route_request;
pub mod native_routes;
pub mod native_runtime;
mod native_sandbox;
mod native_search;
pub mod native_sessions;
mod native_step_view;
mod native_skill_receipts;
mod native_skills;
mod native_slots;
mod native_sources;
mod native_sprint_plan;
mod native_sprint_revision;
mod native_task_proposals;
mod native_technical_timeout;
mod native_timing;
mod native_tool_errors;
mod native_turn_guard;
mod native_work_set;
mod notifier;
mod project_guard;
mod project_release_owner;
mod release_discovery;
mod release_failure_log;
mod release_verification;
mod remote;
pub mod remote_policy;
mod service_hold;
pub mod service_tmp;
mod session_bus;
pub mod short_text_engine;
pub mod shutdown_progress;
pub mod side_chat_files;
mod storage_retention;
pub mod store_locations;
mod terminal;
pub mod tool_path;
mod voice;
pub use launch::LaunchSpec;
use local::{canonical_directory, failure, uid};
pub use local::{connect, read_frame, write_frame};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    net::UnixStream,
    sync::{broadcast, watch, Mutex},
    task::JoinSet,
    time::timeout,
};

/// Observe the Unix peer closing without consuming the next frame. A peer can
/// shut down its write half while still waiting to read the acceptance reply.
async fn wait_for_accept_disconnect(reader: &tokio::net::unix::OwnedReadHalf) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let mut descriptor = libc::pollfd {
        fd: reader.as_ref().as_raw_fd(),
        events: 0,
        revents: 0,
    };
    loop {
        // Nonblocking and scoped to this already-authorized RPC connection.
        let status = unsafe { libc::poll(&mut descriptor, 1, 0) };
        if status < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return Err(io::Error::last_os_error());
        }
        if status > 0 && descriptor.revents & (libc::POLLHUP | libc::POLLERR) != 0 {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn accept_disconnect_wait_preserves_next_frame_and_half_close() {
    use tokio::io::AsyncWriteExt;
    let (mut peer, socket) = UnixStream::pair().unwrap();
    let (reader, _writer) = socket.into_split();
    peer.write_all(b"x").await.unwrap();
    assert!(timeout(
        Duration::from_millis(150),
        wait_for_accept_disconnect(&reader)
    )
    .await
    .is_err());
    let mut saved = [0];
    reader.readable().await.unwrap();
    assert_eq!(reader.try_read(&mut saved).unwrap(), 1);
    assert_eq!(&saved, b"x");
    peer.shutdown().await.unwrap();
    assert!(timeout(
        Duration::from_millis(150),
        wait_for_accept_disconnect(&reader)
    )
    .await
    .is_err());
    drop(peer);
    timeout(Duration::from_secs(1), wait_for_accept_disconnect(&reader))
        .await
        .unwrap()
        .unwrap();
}

#[derive(Clone)]
pub struct Config {
    /// Usually $XDG_RUNTIME_DIR/cortex-workspace; must be private and same-user.
    pub runtime_dir: PathBuf,
    /// Durable private locator registry, separate from every project's .cortex.
    pub state_dir: PathBuf,
    pub allowed_root: PathBuf,
    pub launch: LaunchSpec,
    pub request_timeout: Duration,
    pub shutdown_timeout: Duration,
    pub event_capacity: usize,
}
impl Config {
    pub fn launch_config_root(&self) -> Option<PathBuf> {
        self.launch.dev_config.clone()
    }
    /// Production/native-host defaults; test instances may supply disposable paths.
    /// Missing XDG_RUNTIME_DIR fails closed, never falling back to a public /tmp socket.
    pub fn for_user(allowed_root: PathBuf, mut launch: LaunchSpec) -> io::Result<Self> {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR")
            .ok_or_else(|| failure("runtime_directory_unavailable"))?;
        let state = std::env::var_os("XDG_STATE_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
            .ok_or_else(|| failure("state_directory_unavailable"))?;
        if workspace_protocol::channel::current().is_dev() {
            let config = std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
                .ok_or_else(|| failure("config_directory_unavailable"))?;
            launch.dev_config = Some(workspace_protocol::channel::current().config_dir(&config));
        }
        Ok(Self {
            runtime_dir: workspace_protocol::channel::current()
                .runtime_dir(&PathBuf::from(runtime)),
            state_dir: workspace_protocol::channel::current().state_dir(&state),
            allowed_root,
            launch,
            request_timeout: Duration::from_secs(30),
            shutdown_timeout: Duration::from_secs(3),
            event_capacity: 128,
        })
    }
}
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Activation {
    actor_id: String,
    recorded_at: u64,
}
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Project {
    project_id: String,
    canonical_root: PathBuf,
    display_name: String,
    activation: Option<Activation>,
}
/// Why an activated project has no working child, and when the service tries again.
struct Failure {
    reason: String,
    message: Option<&'static str>,
    attempts: u32,
    retry_at: tokio::time::Instant,
}
struct State {
    projects: Vec<Project>,
    /// A runtime being started. The registry stays available while it opens.
    activating: BTreeSet<String>,
    queued: BTreeSet<String>,
    // ProjectKey equality includes logical root, channel and store placement.
    // Keep ownership even when a registration for a live runtime is detached.
    owners: BTreeMap<cortex_core::ProjectKey, String>,
    blocked: BTreeMap<String, cortex_core::ProjectKey>,
    failures: BTreeMap<String, Failure>,
    native: BTreeMap<String, Arc<native_runtime::Runtime>>,
}
struct RegistryCommit<T> {
    _writer: tokio::sync::OwnedMutexGuard<()>,
    value: T,
    durability: io::Result<()>,
    pollers: Vec<tokio::task::JoinHandle<()>>,
}
/// How often the service looks for an activated project with no working child.
const SUPERVISE_EVERY: Duration = Duration::from_secs(1);
const SUPERVISE_IDLE: Duration = Duration::from_secs(5);
const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_MOST: Duration = Duration::from_secs(60);
/// Concurrent socket connections the service serves at once; later callers wait to be accepted.
pub const CONNECTION_LIMIT: usize = 64;
pub struct Service {
    endpoint: local::Endpoint,
    seeded_native: bool,
    config: Config,
    state: Arc<Mutex<State>>,
    registry_writer: Arc<Mutex<()>>,
    native_activation: tokio::sync::RwLock<()>,
    stopping: AtomicBool,
    /// Closes runtime admission at quiesce. `shutdown` signals completed drain.
    runtime_shutdown: watch::Sender<bool>,
    shutdown: watch::Sender<bool>,
    events: broadcast::Sender<Value>,
    history_follows: tokio::sync::Semaphore,
    moving_history: Arc<std::sync::Mutex<BTreeSet<String>>>,
    /// Wakes the sprint loop for one project after a change that can move a sprint on.
    sprint_wake: native_driver::sprints::SprintWake,
    retention_wake: tokio::sync::Notify,
    helper: machine::Helper,
    editor: Arc<machine::EditorAuthority>,
    code_lsp: machine::code_lsp::Manager,
    searches: directories::Searches,
    core: Arc<core_host::Registry>,
    terminals: Mutex<terminal::Manager>,
    voice: Mutex<voice::Manager>,
    /// The embedded remote-access host, once the real service started it.
    remote: std::sync::OnceLock<remote::Remote>,
    remote_connections: (
        tokio::sync::mpsc::Sender<remote::Connection>,
        Mutex<tokio::sync::mpsc::Receiver<remote::Connection>>,
    ),
    /// Serialize protected phone delivery against disabling remote access and revoking a device.
    remote_authority: Arc<tokio::sync::RwLock<()>>,
    /// Desktop notifications for owner moments, raised by the service itself (see `notifier`).
    notifier: notifier::Notifier,
    /// Stage log and bounds of the orderly stop (`shutdown_progress`).
    stop_progress: Arc<shutdown_progress::Progress>,
}
fn identity() -> io::Result<String> {
    let mut bytes = [0; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(format!(
        "wp_{}",
        bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
    ))
}
fn actor() -> String {
    format!("uid:{}", uid())
}
fn project_path(root: &Path, path: &Path) -> io::Result<PathBuf> {
    let path = canonical_directory(path).map_err(folder_failure)?;
    if !path.starts_with(root)
        || path
            .components()
            .any(|p| p.as_os_str() == ".cortex" || p.as_os_str() == ".cortex-dev")
    {
        return Err(failure("project_path_refused"));
    }
    Ok(path)
}
/// The filesystem's answer in words the owner can be told. Anything else stays what it was.
fn folder_failure(error: io::Error) -> io::Error {
    match error.kind() {
        io::ErrorKind::NotFound => failure("project_folder_missing"),
        io::ErrorKind::PermissionDenied => failure("project_folder_unreadable"),
        io::ErrorKind::NotADirectory => failure("project_folder_not_directory"),
        _ if error.to_string() == "directory_required" => failure("project_folder_not_directory"),
        _ => error,
    }
}
fn writable(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(path.as_os_str().as_bytes())
        .is_ok_and(|path| unsafe { libc::access(path.as_ptr(), libc::W_OK) } == 0)
}
impl Service {
    /// Connection-local failure injection for the native integration harness.
    /// No socket or machine operation exposes this executor.
    #[cfg(any(
        debug_assertions,
        feature = "restart-census",
        feature = "test-observations"
    ))]
    #[doc(hidden)]
    pub async fn fixture_writer(
        &self,
        project: &str,
    ) -> Arc<cortex_core::store::executor::StoreExecutor> {
        self.state.lock().await.native[project]
            .host
            .executor
            .clone()
    }

    pub async fn bind(config: Config) -> io::Result<Arc<Self>> {
        Self::bind_with_mode(config, false).await
    }

    /// The checkout's seeded native browser has no configured engine authority.
    pub async fn bind_seeded_native(mut config: Config) -> io::Result<Arc<Self>> {
        config.launch.native_routes = Some(Arc::new(native_runtime::UnqualifiedRoutes));
        Self::bind_with_mode(config, true).await
    }

    async fn bind_with_mode(mut config: Config, seeded_native: bool) -> io::Result<Arc<Self>> {
        if config.event_capacity == 0
            || config.event_capacity > 1024
            || config.request_timeout.is_zero()
            || config.shutdown_timeout.is_zero()
        {
            return Err(failure("invalid_limits"));
        }
        let endpoint = local::Endpoint::bind(&config.runtime_dir)?;
        config.state_dir = local::private_tree(&config.state_dir)?;
        config.allowed_root = canonical_directory(&config.allowed_root)?;
        if config
            .allowed_root
            .components()
            .any(|p| p.as_os_str() == ".cortex" || p.as_os_str() == ".cortex-dev")
        {
            return Err(failure("private_root_refused"));
        }
        if config
            .state_dir
            .components()
            .chain(config.runtime_dir.components())
            .any(|p| p.as_os_str() == ".cortex" || p.as_os_str() == ".cortex-dev")
        {
            return Err(failure("private_root_refused"));
        }
        native_askpass::configure(&config.state_dir);
        let projects = local::read_registry(&config.state_dir.join("projects.json"))?;
        let mut ids = BTreeSet::new();
        let mut paths = BTreeSet::new();
        for p in &projects {
            // A project's folder can be away (a disk not mounted yet, a deleted folder). That is
            // that project's state, shown on its page. It never keeps the whole machine down.
            if !ids.insert(p.project_id.clone())
                || !paths.insert(p.canonical_root.clone())
                || p.activation.as_ref().is_some_and(|a| a.actor_id != actor())
            {
                return Err(failure("invalid_registry"));
            }
            workspace_protocol::validate("Identity", &json!(p.project_id))
                .map_err(|_| failure("invalid_registry"))?;
        }
        let (shutdown, _) = watch::channel(false);
        let (events, _) = broadcast::channel(config.event_capacity);
        let (remote_tx, remote_rx) = tokio::sync::mpsc::channel(CONNECTION_LIMIT);
        let service = Arc::new(Self {
            endpoint,
            seeded_native,
            config,
            state: Arc::new(Mutex::new(State {
                projects,
                activating: BTreeSet::new(),
                queued: BTreeSet::new(),
                owners: BTreeMap::new(),
                blocked: BTreeMap::new(),
                failures: BTreeMap::new(),
                native: BTreeMap::new(),
            })),
            registry_writer: Arc::default(),
            native_activation: tokio::sync::RwLock::new(()),
            stopping: AtomicBool::new(false),
            runtime_shutdown: watch::channel(false).0,
            shutdown,
            events,
            history_follows: tokio::sync::Semaphore::new(8),
            moving_history: Arc::default(),
            sprint_wake: Default::default(),
            retention_wake: Default::default(),
            helper: machine::Helper::default(),
            editor: Arc::default(),
            code_lsp: Default::default(),
            searches: directories::Searches::default(),
            core: Arc::new(core_host::Registry::default()),
            terminals: Mutex::new(terminal::Manager::default()),
            voice: Mutex::new(voice::Manager::default()),
            remote: std::sync::OnceLock::new(),
            remote_connections: (remote_tx, Mutex::new(remote_rx)),
            remote_authority: Arc::default(),
            notifier: Default::default(),
            stop_progress: Arc::default(),
        });
        Ok(service)
    }
    fn accepting(&self) -> io::Result<()> {
        if self.stopping.load(Ordering::SeqCst) {
            Err(failure("service_stopping"))
        } else {
            Ok(())
        }
    }
    pub fn socket_path(&self) -> &Path {
        &self.endpoint.path
    }
    pub fn subscribe(&self) -> broadcast::Receiver<Value> {
        self.events.subscribe()
    }
    /// Starts the embedded remote-access host (off until the owner enables it; the flag
    /// persists). A host that cannot start leaves the service running and `remote.status`
    /// reporting why. Called once by the real service; bare test services have no host.
    pub async fn start_remote(&self) {
        let relay = workspace_remote::default_relay().map(str::to_owned);
        self.start_remote_with(Vec::new(), relay).await
    }
    /// [`Service::start_remote`] on explicit bind addresses and an explicit default relay
    /// (tests bind loopback only and name no relay, so they never reach the network).
    #[doc(hidden)]
    pub async fn start_remote_with(
        &self,
        bind_addrs: Vec<std::net::SocketAddr>,
        default_relay: Option<String>,
    ) {
        if self.remote.get().is_some() {
            return;
        }
        let started = remote::start(
            &self.config.state_dir,
            self.remote_connections.0.clone(),
            bind_addrs,
            default_relay,
        )
        .await;
        if let remote::Remote::Running(host) = &started {
            // An open settings page rereads remote access whenever the host's state moves.
            let mut changes = host.subscribe();
            let events = self.events.clone();
            tokio::spawn(async move {
                while changes.changed().await.is_ok() {
                    let _ = events.send(json!({"type":"remote_state"}));
                }
            });
        }
        let _ = self.remote.set(started);
    }
    /// Open `sudo` password prompts, each named by its registered project instead of a
    /// folder, and whether a paired phone may answer one with a password.
    async fn sudo_prompts(&self) -> Value {
        let state = self.state.lock().await;
        let prompts: Vec<Value> = native_askpass::pending_with_projects(|root| {
            state
                .projects
                .iter()
                .find(|p| p.canonical_root == root)
                .map(|p| p.project_id.clone())
        })
        .into_iter()
        .map(|mut prompt| {
            let root = prompt
                .as_object_mut()
                .and_then(|p| p.remove("projectRoot"))
                .unwrap_or(Value::Null);
            let project = state
                .projects
                .iter()
                .find(|p| root.as_str() == p.canonical_root.to_str());
            prompt["projectId"] = json!(project.map(|p| &p.project_id));
            prompt["projectName"] = json!(project.map(|p| &p.display_name));
            prompt
        })
        .collect();
        json!({"prompts":prompts,"phoneAnswers":native_askpass::phone_allowed()})
    }
    pub async fn projects(&self) -> Value {
        let state = self.state.lock().await;
        let moving = self.moving_history.lock().unwrap();
        Value::Array(
            state
                .projects
                .iter()
                .map(|project| {
                    let mut view = json!(project);
                    if moving.contains(&project.project_id) {
                        view["movingHistory"] = json!(true);
                    }
                    view
                })
                .collect(),
        )
    }
    fn engine_setup(&self) -> Value {
        let base = self.config.launch.dev_config.clone().or_else(|| {
            std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        });
        let mut statuses = serde_json::Map::new();
        for engine in ["codex-acp", "claude-agent-acp"] {
            let phase = base
                .as_ref()
                .and_then(|base| {
                    let directory = local::canonical_directory(&base.join("cortex")).ok()?;
                    match config_read_model::engine_setup_observation(&directory, engine) {
                        Ok((phase, _, _)) => phase.as_str().map(str::to_owned),
                        Err(_) => Some("setup_failed".to_owned()),
                    }
                })
                .unwrap_or_else(|| "not_started".into());
            statuses.insert(engine.into(), json!(phase));
        }
        Value::Object(statuses)
    }
    pub async fn status(&self) -> Value {
        json!({"stopping":self.stopping.load(Ordering::SeqCst),"actorId":actor(),
            "channel":workspace_protocol::channel::current().name,"application":workspace_protocol::channel::current().title,
            "engines":self.engine_setup(),"notifications":self.notifier.status(),"transport":"unix",
            "protocol":{"major":workspace_protocol::WIRE_MAJOR,"minor":workspace_protocol::WIRE_MINOR}})
    }
    pub async fn project_status(&self, id: &str) -> io::Result<Value> {
        let state = self.state.lock().await;
        if !state.projects.iter().any(|p| p.project_id == id) {
            return Err(failure("project_not_found"));
        }
        if state.native.contains_key(id) {
            return Ok(
                json!({"ready":true,"state":"ready","recovery":"fresh","executionHost":"rust",
                "capabilities":native_runtime::capabilities()?}),
            );
        }
        let failed = state.failures.get(id);
        if self.moving_history.lock().unwrap().contains(id) {
            return Ok(
                json!({"ready":false,"state":"starting","recovery":"unknown","movingHistory":true}),
            );
        }
        let mut reply = if state.activating.contains(id) {
            json!({"ready":false,"state":"starting","recovery":"unknown","reason":failed.map(|f| &f.reason)})
        } else if let Some(failure) = failed {
            json!({"ready":false,"state":"failed","recovery":"unknown","reason":failure.reason})
        } else {
            json!({"ready":false,"state":"inactive","recovery":"unknown","reason":"project_inactive_or_activation_unavailable"})
        };
        if let Some(message) = failed.and_then(|f| f.message) {
            reply["message"] = json!(message);
        }
        Ok(reply)
    }
    fn home_path(&self, path: &Path) -> io::Result<PathBuf> {
        let path = match path.strip_prefix("~") {
            Ok(rest) => std::env::var_os("HOME")
                .map(PathBuf::from)
                .ok_or_else(|| failure("absolute_path_required"))?
                .join(rest),
            Err(_) => path.to_path_buf(),
        };
        if !path.is_absolute() {
            return Err(failure("absolute_path_required"));
        }
        Ok(path)
    }
    fn private_path(&self, candidate: &Path) -> bool {
        !candidate.starts_with(&self.config.allowed_root)
            || candidate.starts_with(&self.config.state_dir)
            || candidate.starts_with(self.endpoint.path.parent().unwrap_or(Path::new("/")))
            || candidate
                .components()
                .any(|p| p.as_os_str() == ".cortex" || p.as_os_str() == ".cortex-dev")
    }
    /// The real folder a request names. Links are followed here, once, so everything later
    /// works on one exact root; the private stores and read-only trees stay out of reach.
    fn project_folder(&self, path: &Path, create: bool) -> io::Result<PathBuf> {
        let path = self.home_path(path)?;
        let refused = |candidate: &Path| self.private_path(candidate);
        if create && !path.exists() {
            if path
                .components()
                .any(|p| matches!(p, std::path::Component::ParentDir))
            {
                return Err(failure("invalid_path"));
            }
            let mut existing = path.as_path();
            while !existing.exists() {
                existing = existing
                    .parent()
                    .ok_or_else(|| failure("project_folder_missing"))?;
            }
            if refused(
                &existing
                    .canonicalize()
                    .map_err(folder_failure)?
                    .join(path.strip_prefix(existing).unwrap_or(Path::new(""))),
            ) {
                return Err(failure("project_path_refused"));
            }
            std::fs::create_dir_all(&path).map_err(folder_failure)?;
        }
        let real = path.canonicalize().map_err(folder_failure)?;
        if !real.is_dir() {
            return Err(failure("project_folder_not_directory"));
        }
        if refused(&real) {
            return Err(failure("project_path_refused"));
        }
        if !writable(&real) {
            return Err(failure("project_folder_not_writable"));
        }
        project_path(&self.config.allowed_root, &real)
    }
    /// A new empty folder inside one that exists, refused when the name is already taken. The
    /// parent's links are resolved once, like any other project path.
    fn new_folder(&self, path: &Path) -> io::Result<PathBuf> {
        let path = self.home_path(path)?;
        let (parent, name) = path
            .parent()
            .zip(path.file_name())
            .ok_or_else(|| failure("invalid_path"))?;
        if path
            .components()
            .any(|p| matches!(p, std::path::Component::ParentDir))
        {
            return Err(failure("invalid_path"));
        }
        let parent = parent.canonicalize().map_err(folder_failure)?;
        if !parent.is_dir() {
            return Err(failure("project_folder_not_directory"));
        }
        let folder = parent.join(name);
        if self.private_path(&folder) {
            return Err(failure("project_path_refused"));
        }
        if !writable(&parent) {
            return Err(failure("project_folder_not_writable"));
        }
        std::fs::create_dir(&folder).map_err(|error| match error.kind() {
            io::ErrorKind::AlreadyExists => failure("project_folder_exists"),
            io::ErrorKind::PermissionDenied => failure("project_folder_not_writable"),
            _ => folder_failure(error),
        })?;
        Ok(folder)
    }
    pub async fn register(&self, path: &Path, name: &str) -> io::Result<Value> {
        self.register_folder(path, name, false).await
    }
    pub async fn register_folder(
        &self,
        path: &Path,
        name: &str,
        create: bool,
    ) -> io::Result<Value> {
        self.accepting()?;
        if name.is_empty() || name.chars().count() > 256 {
            return Err(failure("invalid_display_name"));
        }
        self.register_root(self.project_folder(path, create)?, name)
            .await
    }
    pub async fn register_new_folder(&self, path: &Path, name: &str) -> io::Result<Value> {
        self.accepting()?;
        if name.is_empty() || name.chars().count() > 256 {
            return Err(failure("invalid_display_name"));
        }
        let created = self.new_folder(path)?;
        let registered = match self.project_folder(&created, false) {
            Ok(root) => self.register_root(root, name).await,
            Err(error) => Err(error),
        };
        // A folder made for a project that was refused is not left behind.
        if registered.is_err()
            && !self
                .state
                .lock()
                .await
                .projects
                .iter()
                .any(|p| p.canonical_root == created)
        {
            let _ = std::fs::remove_dir(&created);
        }
        registered
    }
    /// Keep a cancellable caller from abandoning a published registry before
    /// the in-memory view catches up. Only registry writers queue behind disk I/O.
    async fn edit_registry<T: Send + 'static>(
        &self,
        removed: Option<String>,
        edit: impl FnOnce(&mut Vec<Project>) -> io::Result<T> + Send + 'static,
    ) -> io::Result<RegistryCommit<T>> {
        let writer = self.registry_writer.clone().lock_owned().await;
        self.accepting()?;
        let path = self.config.state_dir.join("projects.json");
        let state = self.state.clone();
        let core = self.core.clone();
        let previous = state.lock().await.projects.clone();
        tokio::task::spawn_blocking(move || {
            let lock = local::registry_lock(&path)?;
            let mut projects = local::read_registry(&path)?;
            if projects != previous {
                // A different service updated the registry. Never overwrite
                // registrations with this service's stale snapshot.
                return Err(failure("registry_changed"));
            }
            let value = edit(&mut projects)?;
            let durability = if projects != previous {
                local::publish_registry(&path, &projects)?.durability
            } else {
                Ok(())
            };
            drop(lock);
            let mut state = state.blocking_lock();
            state.projects = projects;
            let pollers = if let Some(id) = removed {
                state.failures.remove(&id);
                state.blocked.remove(&id);
                native_askpass::saved::revoke_project(&id);
                core.remove(&id)
            } else {
                Vec::new()
            };
            Ok(RegistryCommit {
                _writer: writer,
                value,
                durability,
                pollers,
            })
        })
        .await
        .map_err(|_| failure("registry_unavailable"))?
    }

    async fn register_root(&self, canonical_root: PathBuf, name: &str) -> io::Result<Value> {
        let path = self.config.state_dir.join("removed-projects.json");
        let name = name.to_owned();
        let commit = self
            .edit_registry(None, move |projects| {
                project_guard::check(&canonical_root)?;
                if let Some(p) = projects.iter().find(|p| p.canonical_root == canonical_root) {
                    return Ok(json!(p));
                }
                project_guard::reserve(&canonical_root)?;
                let detached = local::read_registry(&path)?;
                let previous = detached.iter().find(|p| p.canonical_root == canonical_root);
                let project = Project {
                    project_id: match previous {
                        Some(p) => p.project_id.clone(),
                        None => identity()?,
                    },
                    canonical_root,
                    display_name: name,
                    activation: None,
                };
                let view = json!(project);
                projects.push(project);
                Ok(view)
            })
            .await?;
        commit.durability?;
        Ok(commit.value)
    }
    pub async fn rename(&self, id: &str, name: &str) -> io::Result<Value> {
        self.accepting()?;
        if name.trim().is_empty() || name.chars().count() > 256 {
            return Err(failure("invalid_display_name"));
        }
        let (id, name) = (id.to_owned(), name.to_owned());
        let commit = self
            .edit_registry(None, move |projects| {
                let project = projects
                    .iter_mut()
                    .find(|p| p.project_id == id)
                    .ok_or_else(|| failure("project_not_found"))?;
                project.display_name = name;
                Ok(json!(project))
            })
            .await?;
        commit.durability?;
        Ok(commit.value)
    }
    pub async fn remove(&self, id: &str) -> io::Result<Value> {
        self.accepting()?;
        let path = self.config.state_dir.join("removed-projects.json");
        let target = id.to_owned();
        let commit = self
            .edit_registry(Some(target.clone()), move |projects| {
                let index = projects
                    .iter()
                    .position(|p| p.project_id == target)
                    .ok_or_else(|| failure("project_not_found"))?;
                let removed = projects.remove(index);
                let mut detached = local::read_registry(&path)?;
                if !detached.iter().any(|p| p.project_id == target) {
                    detached.push(removed);
                    local::save_registry(&path, &detached)?;
                }
                Ok(())
            })
            .await?;
        for poller in commit.pollers {
            let _ = poller.await;
        }
        self.code_lsp.close(Some(id)).await;
        self.terminals.lock().await.remove(id).await;
        commit.durability?;
        Ok(json!({"outcome":"removed"}))
    }
    pub async fn activate(&self, id: &str) -> io::Result<Value> {
        self.activate_inner(id, Path::new(native_recovery::SYSTEM_PROC))
            .await
    }
    async fn prepare_activation(
        &self,
        id: &str,
        recovering: bool,
    ) -> io::Result<Option<cortex_core::ProjectKey>> {
        let allowed = self.config.allowed_root.clone();
        let target = id.to_owned();
        let commit = self
            .edit_registry(None, move |projects| {
                let project = projects
                    .iter_mut()
                    .find(|p| p.project_id == target)
                    .ok_or_else(|| failure("project_not_found"))?;
                // A queued retry can outlive removal and re-registration. It may
                // consume an existing activation but cannot create a fresh one.
                if recovering && project.activation.is_none() {
                    return Err(failure("project_inactive"));
                }
                let root = project_path(&allowed, &project.canonical_root)?;
                project_guard::activate(&root)?;
                if project.activation.is_none() {
                    project.activation = Some(Activation {
                        actor_id: actor(),
                        recorded_at: SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map_err(|_| failure("clock_error"))?
                            .as_secs(),
                    });
                }
                Ok(native_runtime::key(&root).map_err(local::core_failure))
            })
            .await?;
        commit.durability?;
        let key = commit.value?;
        let mut state = self.state.lock().await;
        self.accepting()?;
        if state.activating.contains(id) {
            return Err(failure("project_activation_running"));
        }
        // Only a runtime bound to this exact registration can serve its requests.
        // Another checkout's scheduler owns the store, never this checkout.
        if state.native.contains_key(id) {
            if state
                .owners
                .get_key_value(&key)
                .is_some_and(|(active, owner)| {
                    owner == id && active.checkout_root() == key.checkout_root()
                })
            {
                return Ok(None);
            }
            return Err(failure("project_context_conflict"));
        }
        if state.owners.get(&key).is_some_and(|owner| {
            state.native.contains_key(owner) || state.activating.contains(owner)
        }) {
            state.blocked.insert(id.into(), key);
            return Err(failure("scheduler_owner_busy"));
        }
        state.blocked.remove(id);
        state.owners.remove(&key);
        state.owners.insert(key.clone(), id.into());
        state.activating.insert(id.into());
        Ok(Some(key))
    }
    fn note_failure(state: &mut State, id: &str, error: &io::Error) {
        let attempts = state
            .failures
            .get(id)
            .map_or(0, |f| f.attempts)
            .saturating_add(1);
        let wait = RETRY_FIRST
            .saturating_mul(1u32 << attempts.min(6))
            .min(RETRY_MOST);
        state.failures.insert(
            id.into(),
            Failure {
                reason: error.to_string(),
                message: local::storage_diagnostic(error).map(|d| d.message),
                attempts,
                retry_at: tokio::time::Instant::now() + wait,
            },
        );
    }
    async fn activate_inner(&self, id: &str, engine_proc: &Path) -> io::Result<Value> {
        Box::pin(self.start_runtime(id, engine_proc, false)).await
    }
    async fn start_runtime(
        &self,
        id: &str,
        engine_proc: &Path,
        recovering: bool,
    ) -> io::Result<Value> {
        self.accepting()?;
        let key = match self.prepare_activation(id, recovering).await {
            Ok(Some(key)) => key,
            Ok(None) => return Ok(json!({"projectId":id,"alreadyActive":true})),
            Err(error) => {
                if !matches!(
                    error.to_string().as_str(),
                    "project_activation_running"
                        | "project_not_found"
                        | "project_inactive"
                        | "service_stopping"
                ) {
                    let mut state = self.state.lock().await;
                    if state.projects.iter().any(|p| p.project_id == id)
                        && !state.native.contains_key(id)
                    {
                        Self::note_failure(&mut state, id, &error);
                    }
                    drop(state);
                    self.project_changed(id);
                }
                return Err(error);
            }
        };
        self.project_changed(id);
        {
            // Stop must observe every owner opened before its settlement boundary,
            // without holding the machine state mutex over store recovery.
            let _activation = self.native_activation.read().await;
            if let Err(error) = self.accepting() {
                let mut state = self.state.lock().await;
                state.activating.remove(id);
                state.owners.remove(&key);
                return Err(error);
            }
            let opened = {
                let key = key.clone();
                let id = id.to_owned();
                let routes = self
                    .config
                    .launch
                    .native_routes
                    .clone()
                    .unwrap_or_else(|| Arc::new(native_runtime::UnqualifiedRoutes));
                let maintenance_state = self.config.state_dir.clone();
                let shutdown = self.runtime_shutdown.clone();
                let observe = self.relocation_observer(id.clone());
                tokio::task::spawn_blocking(move || {
                    let root = key.checkout_root().to_owned();
                    if native_runtime::key(&root)? != key {
                        return Err(cortex_core::CoreError::Refused("project_context_conflict"));
                    }
                    let key = key.observe_relocation(observe);
                    // History lives only in the channel's state root: a project-local
                    // store is moved there by this open, then its verified project-side
                    // copy is removed (only for a store moved by this very activation; any
                    // other retained original is left to `cleanup-original`). A refused move
                    // leaves the store in place and the next activation retries it.
                    // A missing store can resolve to the local path too. Only an
                    // actual local database needs the relocation/cleanup pass.
                    // Otherwise the fenced writer is the sole initializer.
                    let local_before = key.store_root().is_some()
                        && key.clone().resolve_existing().is_ok_and(|k| {
                            k.directory() == key.anchor_directory() && k.database().is_file()
                        });
                    if local_before
                        && cortex_core::store::Store::open(
                            key.clone(),
                            cortex_core::store::OpenMode::Initialize,
                        )
                        .is_ok()
                    {
                        match cortex_core::store::administration::discard_relocated_originals(&key)
                        {
                            Ok(true) => eprintln!(
                                "cortex: removed the project-side copy of the history of {}",
                                root.display()
                            ),
                            Ok(false) => {}
                            Err(error) => eprintln!(
                                "cortex: kept the project-side copy of the history of {} ({})",
                                root.display(),
                                error.code()
                            ),
                        }
                    }
                    native_runtime::Runtime::open_workspace(
                        &root,
                        key,
                        &id,
                        routes,
                        maintenance_state,
                        shutdown,
                    )
                })
                .await
                .map_err(|_| failure("storage_unavailable"))
                .and_then(|result| result.map_err(local::core_failure))
            };
            let opened = match opened {
                // A stop that began while the store opened starts no recovery: the
                // opened runtime is dropped and the next start recovers the project.
                Ok(_) if self.stopping.load(Ordering::SeqCst) => Err(failure("service_stopping")),
                Ok(mut runtime) => {
                    runtime.workspace_updates = Some(self.events.clone());
                    let runtime = Arc::new(runtime);
                    match Box::pin(runtime.recover_from(engine_proc)).await {
                        // An answered stop question whose relaunch a restart interrupted
                        // is resumed, never left in RECOVERING. A failure to relaunch
                        // leaves an explicit, stoppable task, not a failed project.
                        Ok(()) => {
                            let _ = runtime.recover_pull_resolution(id).await;
                            let _ = Box::pin(runtime.continue_owed_tasks()).await;
                            Ok(runtime)
                        }
                        Err(error) => Err(local::core_failure(error)),
                    }
                }
                Err(error) => Err(error),
            };
            let mut state = self.state.lock().await;
            state.activating.remove(id);
            match opened {
                Ok(runtime) => {
                    // Opened after the stop collected its runtimes (its activation stage
                    // ran out): admit nothing more here either.
                    if self.stopping.load(Ordering::SeqCst) {
                        runtime.begin_stop();
                    }
                    state.native.insert(id.into(), runtime);
                    state.failures.remove(id);
                    drop(state);
                    // A project that just opened gets its first sprint pass now, not on some later wake.
                    self.sprint_wake.project(id);
                    self.retention_wake.notify_one();
                    self.project_changed(id);
                    return Ok(json!({"projectId":id,"executionHost":"rust","recovery":"fresh"}));
                }
                Err(e) => {
                    state.owners.remove(&key);
                    if state.projects.iter().any(|p| p.project_id == id) {
                        Self::note_failure(&mut state, id, &e);
                    }
                    drop(state);
                    self.project_changed(id);
                    return Err(e);
                }
            }
        }
    }
    /// A project gained or lost its runtime. Windows reread the machine, which stays connected.
    fn project_changed(&self, id: &str) {
        let _ = self
            .events
            .send(json!({"projectId":id,"type":"project_state"}));
    }
    fn relocation_observer(&self, project: String) -> impl Fn(bool) + Send + Sync + 'static {
        let moving = self.moving_history.clone();
        let events = self.events.clone();
        move |active| {
            let mut moving = moving.lock().unwrap();
            if active {
                moving.insert(project.clone());
            } else {
                moving.remove(&project);
            }
            let _ = events
                .send(json!({"projectId":project,"type":"project_state","movingHistory":active}));
        }
    }
    /// Starts what an earlier activation authorized and the service does not have running: after
    /// a restart or a folder coming back. Never a task, only its runtime.
    async fn recover(self: &Arc<Self>) -> bool {
        let now = tokio::time::Instant::now();
        let due: Vec<_> = {
            let mut state = self.state.lock().await;
            let activated: Vec<_> = state
                .projects
                .iter()
                .filter(|p| p.activation.is_some())
                .map(|p| p.project_id.clone())
                .collect();
            let mut due = vec![];
            for id in activated {
                if state.activating.contains(&id)
                    || state.native.contains_key(&id)
                    || state
                        .blocked
                        .get(&id)
                        .and_then(|key| state.owners.get(key))
                        .is_some_and(|owner| {
                            state.native.contains_key(owner) || state.activating.contains(owner)
                        })
                    || state.failures.get(&id).is_some_and(|f| f.retry_at > now)
                    || !state.queued.insert(id.clone())
                {
                    continue;
                }
                due.push(id);
            }
            due
        };
        let pending = !due.is_empty();
        for id in due {
            let service = self.clone();
            tokio::spawn(async move {
                let _ = service
                    .start_runtime(&id, Path::new(native_recovery::SYSTEM_PROC), true)
                    .await;
                service.state.lock().await.queued.remove(&id);
            });
        }
        pending
    }
    async fn supervise(self: Arc<Self>) {
        let mut shutdown = self.shutdown.subscribe();
        // A stop ends the pass loop at entry, not when the stop has settled: no
        // recovery or dispatch starts while the runtimes drain.
        while !*shutdown.borrow_and_update()
            && !self.stopping.load(std::sync::atomic::Ordering::SeqCst)
        {
            // Nothing waiting to be restarted: look again rarely instead of every second.
            let every = if self.recover().await {
                SUPERVISE_EVERY
            } else {
                SUPERVISE_IDLE
            };
            tokio::select! {
                _ = shutdown.changed() => (),
                _ = tokio::time::sleep(every) => (),
            }
        }
    }
    pub async fn workspace(&self, mut request: Value) -> io::Result<Value> {
        self.accepting()?;
        let command = request.get("payload").is_some();
        if command {
            request["actorId"] = json!(actor());
            request["payload"] = self.resolved_attachments(request["payload"].take()).await?;
        }
        workspace_protocol::validate(if command { "Command" } else { "Query" }, &request)
            .map_err(|_| failure("invalid_workspace_request"))?;
        if request["protocol"]["major"] != 1 {
            return Err(failure("version_mismatch"));
        }
        let project = request["projectId"]
            .as_str()
            .ok_or_else(|| failure("invalid_project"))?;
        let native = self.state.lock().await.native.get(project).cloned();
        if let Some(native) = native {
            if !command && request["operation"] == "history.page" {
                // The same core projection `native.query` serves.
                let reply = self.native_query(json!({"protocol":{"major":2,"mapping":2},
                    "requestId":request["requestId"],"projectId":project,"operation":"history.page",
                    "payload":{"target":request["target"],"cursor":request.get("cursor").cloned().unwrap_or(Value::Null),
                        "limit":request.get("limit").cloned().unwrap_or(json!(100))}})).await?;
                return Ok(reply["data"]["value"].clone());
            }
            let answered = command && request["operation"] == "decisions.answer";
            let project = project.to_owned();
            let reply = native.command(project.clone(), request).await;
            if answered && reply.is_ok() {
                self.retain_answer_files(&project).await;
            }
            return reply;
        }
        Err(self.inactive(project).await)
    }
    /// The files of a recorded answer are kept like message files from this moment on.
    /// Best effort: the next product read references whatever this could not.
    async fn retain_answer_files(&self, project: &str) {
        let root = self
            .state
            .lock()
            .await
            .projects
            .iter()
            .find(|p| p.project_id == project)
            .map(|p| p.canonical_root.clone());
        let Some(root) = root else {
            return;
        };
        let (state, project) = (self.config.state_dir.clone(), project.to_owned());
        let _ = tokio::task::spawn_blocking(move || {
            machine::attachment_files::retain_answer_files(&root, &state, &project)
        })
        .await;
    }
    /// Why a project has no native runtime: unknown, or registered but not running.
    async fn inactive(&self, project: &str) -> io::Error {
        let state = self.state.lock().await;
        let Some(locator) = state.projects.iter().find(|p| p.project_id == project) else {
            return failure("project_not_found");
        };
        match project_guard::check(&locator.canonical_root) {
            Ok(()) => failure("project_inactive"),
            Err(error) => error,
        }
    }
    pub async fn receive_event(
        &self,
        receiver: &mut broadcast::Receiver<Value>,
    ) -> io::Result<Value> {
        match receiver.recv().await {
            Ok(event) => Ok(event),
            Err(broadcast::error::RecvError::Lagged(_)) => {
                Ok(json!({"type":"resync_required","reason":"subscription_overflow"}))
            }
            Err(_) => Err(failure("subscription_closed")),
        }
    }
    pub async fn cancel_execution(&self, id: &str, execution: &str) -> io::Result<Value> {
        self.accepting()?;
        let native = self.state.lock().await.native.get(id).cloned();
        if let Some(native) = native {
            let result = native.stop_execution(id.into(), execution.into()).await;
            self.notifier.touch(id);
            return result;
        }
        Err(self.inactive(id).await)
    }
    /// Owner files travel as saved references (`product.attachment`). Core and the engine
    /// prompt get the bodies read here, at this moment; inline bytes are refused here.
    async fn resolved_attachments(&self, mut value: Value) -> io::Result<Value> {
        if !machine::attachment_files::needs_resolution(&value) {
            return Ok(value);
        }
        let state = self.config.state_dir.clone();
        tokio::task::spawn_blocking(move || {
            machine::attachment_files::resolve_all(&state, &mut value)
                .map(|()| value)
                .map_err(|e| failure(e.code))
        })
        .await
        .map_err(|_| failure("machine_tool_failed"))?
    }
    /// A message for the bound session goes down the same prompt path as the owner's first one.
    /// The reply comes when that turn ends, so what is confirmed here is delivery, not completion.
    pub async fn prompt_execution(
        &self,
        id: &str,
        execution: &str,
        text: &str,
        request_id: Option<&str>,
        attachments: Value,
    ) -> io::Result<Value> {
        self.accepting()?;
        let native = self.state.lock().await.native.get(id).cloned();
        if let Some(native) = native {
            // Files are checked and decoded once here and travel as a trusted capture; the
            // request itself never carries file bytes.
            let capture = match attachments.as_array() {
                Some(items) if items.is_empty() => None,
                _ => Some(
                    cortex_core::input::capture_from_wire(
                        &self
                            .resolved_attachments(json!({"attachments":attachments}))
                            .await?["attachments"],
                    )
                    .map_err(|e| failure(e.code()))?,
                ),
            };
            return native.control_input(id.into(), json!({"projectId":id,"executionId":execution,"action":"prompt","text":text,"attachments":[],"requestId":match request_id {Some(key)=>key.to_owned(),None=>format!("owner-{}",identity()?)}}), capture).await;
        }
        Err(self.inactive(id).await)
    }
    pub async fn control_execution(&self, params: Value) -> io::Result<Value> {
        self.accepting()?;
        let project = params["projectId"]
            .as_str()
            .ok_or_else(|| failure("invalid_project"))?
            .to_owned();
        params["executionId"]
            .as_str()
            .ok_or_else(|| failure("invalid_execution"))?;
        let native = self.state.lock().await.native.get(&project).cloned();
        if let Some(native) = native {
            if params["action"] == "handoff_merge" {
                let capture = match params.get("attachments") {
                    None => None,
                    Some(Value::Array(items)) if items.is_empty() => None,
                    Some(items) => Some(
                        cortex_core::input::capture_from_wire(
                            &self
                                .resolved_attachments(json!({"attachments":items}))
                                .await?["attachments"],
                        )
                        .map_err(|e| failure(e.code()))?,
                    ),
                };
                let result = native.control_input(project.clone(), params, capture).await;
                self.notifier.touch(&project);
                self.project_changed(&project);
                return result;
            }
            let merge = matches!(
                params["action"].as_str(),
                Some("inspect_merge" | "request_merge_checks")
            );
            let result = native.control(project.clone(), params).await;
            if merge {
                self.notifier.touch(&project);
                self.project_changed(&project);
            }
            return result;
        }
        Err(self.inactive(&project).await)
    }
    pub async fn stop(&self) -> io::Result<()> {
        if self.stopping.swap(true, Ordering::SeqCst) {
            let mut shutdown = self.shutdown.subscribe();
            while !*shutdown.borrow_and_update() {
                if shutdown.changed().await.is_err() {
                    break;
                }
            }
            return Ok(());
        }
        self.finish_stop().await
    }
    /// The stage log and bounds of this service's orderly stop.
    pub fn stop_progress(&self) -> Arc<shutdown_progress::Progress> {
        self.stop_progress.clone()
    }
    /// The orderly stop, one bounded stage at a time (`shutdown_progress`). The live
    /// runtimes stop admitting work at entry; their drains come before the auxiliary
    /// stages so restart evidence is recorded first. Whatever a stage bound cuts short is
    /// left to the next start, which recovers it from the store.
    async fn finish_stop(&self) -> io::Result<()> {
        use shutdown_progress::STOP_BOUND;
        const AUXILIARY: Duration = Duration::from_secs(2);
        const ACTIVATIONS: Duration = Duration::from_secs(3);
        /// Left for the stages after the runtime drains.
        const AFTER_RUNTIMES: Duration = Duration::from_secs(5);
        let progress = self.stop_progress.clone();
        progress.begin();
        // Close admission for every runtime, even one whose activation has not yet
        // inserted it in the runtime map. Existing receipts drain below.
        self.runtime_shutdown.send_replace(true);
        native_askpass::saved::close();
        let native: Vec<_> = self.state.lock().await.native.values().cloned().collect();
        for runtime in &native {
            runtime.begin_stop();
        }
        progress.note("quiesce", "done", Duration::ZERO);
        // Remote devices lose their tunnel first; the persisted on/off flag is kept.
        if let Some(remote::Remote::Running(host)) = self.remote.get() {
            progress
                .stage("remote", progress.within(AUXILIARY), host.shutdown())
                .await;
        }
        // An activation in progress finishes opening (or sees the stop and drops its
        // runtime) before the runtimes are collected.
        let activations = progress
            .stage(
                "activations",
                progress.within(ACTIVATIONS),
                self.native_activation.write(),
            )
            .await;
        let native: Vec<_> = self
            .state
            .lock()
            .await
            .native
            .iter()
            .map(|(id, runtime)| (id.clone(), runtime.clone()))
            .collect();
        let budget = progress
            .remaining()
            .saturating_sub(AFTER_RUNTIMES)
            .max(Duration::from_secs(1));
        let deadline = tokio::time::Instant::now() + budget;
        let drains = futures::future::join_all(native.iter().map(|(id, runtime)| {
            let progress = progress.clone();
            async move {
                let summary = runtime.shutdown_until(deadline).await;
                progress.detail(&format!("project={id} {summary}"));
            }
        }));
        // The runtimes bound their own drains; the extra second only covers the log lines.
        progress
            .stage(
                "native_runtimes",
                progress.within(budget + Duration::from_secs(1)),
                drains,
            )
            .await;
        drop(activations);
        progress
            .stage(
                "projection_readers",
                progress.within(AUXILIARY),
                self.core.shutdown(),
            )
            .await;
        progress
            .stage(
                "code_lsp",
                progress.within(AUXILIARY),
                self.code_lsp.close(None),
            )
            .await;
        progress
            .stage("voice", progress.within(Duration::from_secs(1)), async {
                self.voice.lock().await.stop().await
            })
            .await;
        progress
            .stage(
                "terminals",
                progress.within(Duration::from_secs(1)),
                async { self.terminals.lock().await.stop().await },
            )
            .await;
        let _ = self.shutdown.send_replace(true);
        progress.note(
            "service_settled",
            if progress.elapsed() < STOP_BOUND {
                "done"
            } else {
                "bound_reached"
            },
            Duration::ZERO,
        );
        Ok(())
    }
    pub async fn serve(self: Arc<Self>) -> io::Result<()> {
        let _cpu_sampler = native_resources::start_cpu_sampling();
        self.serve_with_retention_clock(SystemTime::now).await
    }

    async fn serve_with_retention_clock(
        self: Arc<Self>,
        wall_clock: impl Fn() -> SystemTime + Send + 'static,
    ) -> io::Result<()> {
        if !self.seeded_native {
            if let Err(error) = machine::routing_cleanup::startup(&self.config) {
                eprintln!(
                    "workspace-service: model cleanup startup refused ({})",
                    error.code
                );
                if error.code == "machine_outcome_unknown" {
                    // Do not dispatch using a possibly half-installed cleanup.
                    return Err(io::Error::other(error.code));
                }
            }
        }
        let mut shutdown = self.shutdown.subscribe();
        let mut connections = JoinSet::new();
        let mut remote_connections = self.remote_connections.1.lock().await;
        let saved_sweep = tokio::spawn(async {
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let _ = timeout(Duration::from_secs(5), native_askpass::saved::sweep()).await;
            }
        });
        let supervisor = tokio::spawn(self.clone().supervise());
        // Native projects have no child queue loop; this plans and runs their sprints.
        let native_sprints =
            (!self.seeded_native).then(|| tokio::spawn(self.clone().native_sprints()));
        let technical_timeouts = tokio::spawn(self.clone().technical_question_timeouts());
        // Every active task has a live attempt or a recorded wait; one that has neither is
        // handed to its coordinator.
        let native_liveness =
            (!self.seeded_native).then(|| tokio::spawn(self.clone().native_liveness()));
        let (retention_stop, stop_retention) = watch::channel(());
        let retention = tokio::spawn(self.clone().storage_retention(stop_retention, wall_clock));
        let result = loop {
            if *shutdown.borrow() {
                break Ok(());
            }
            tokio::select! {
                _=shutdown.changed()=>(),
                // At the connection bound the next caller waits in the listen backlog until a
                // connection ends. Accepting and dropping it would read as a lost service to a
                // client whose own busy reads hold the other connections.
                accepted=self.endpoint.listener.accept(),if connections.len()<CONNECTION_LIMIT=>{
                    let (stream, _) = match accepted {
                        Ok(accepted) => accepted,
                        Err(error) => break Err(error),
                    };
                    if local::authorize(&stream).is_err() { continue; }
                    let service=self.clone();
                    connections.spawn(async move {
                        let _ = service.client(stream).await;
                    });
                }
                Some((stream, origin)) = remote_connections.recv(), if connections.len() < CONNECTION_LIMIT => {
                    let service = self.clone();
                    connections.spawn(async move { let _ = service.client_from(stream, origin).await; });
                }
                _=connections.join_next(),if !connections.is_empty()=>(),
            }
        };
        drop(retention_stop);
        saved_sweep.abort();
        let _ = saved_sweep.await;
        native_askpass::saved::close();
        supervisor.abort();
        technical_timeouts.abort();
        if let Some(native_sprints) = &native_sprints {
            native_sprints.abort();
        }
        if let Some(native_liveness) = &native_liveness {
            native_liveness.abort();
        }
        connections.abort_all();
        while connections.join_next().await.is_some() {}
        self.code_lsp.close(None).await;
        self.core.shutdown().await;
        // Abort requests alone do not drop task-owned Arcs or the endpoint lock.
        // Observe the background owners before reporting the server settled.
        let _ = supervisor.await;
        let _ = technical_timeouts.await;
        if let Some(native_sprints) = native_sprints {
            let _ = native_sprints.await;
        }
        if let Some(native_liveness) = native_liveness {
            let _ = native_liveness.await;
        }
        let _ = retention.await;
        result
    }
    async fn client(self: Arc<Self>, stream: UnixStream) -> io::Result<()> {
        self.client_from(stream, native_askpass::saved::Origin::Desktop)
            .await
    }

    async fn client_from(
        self: Arc<Self>,
        stream: UnixStream,
        origin: native_askpass::saved::Origin,
    ) -> io::Result<()> {
        local::authorize(&stream)?;
        let (mut reader, mut writer) = stream.into_split();
        let mut subscription = None;
        let mut code_events = None;
        let mut first_request = true;
        loop {
            let message = {
                // read_exact is not cancellation-safe after consuming a frame prefix.
                // Keep the same future alive while subscription events are delivered.
                let frame = read_frame(&mut reader);
                tokio::pin!(frame);
                loop {
                    if let Some(receiver) = subscription.as_mut() {
                        tokio::select! {
                            message=&mut frame=>break message?,
                            event=async {
                                match code_events.as_mut() {
                                    Some(receiver) => match self.receive_event(receiver).await? {
                                        event if event["type"] == "resync_required" => Ok::<Value, io::Error>(json!({"type":"code_lsp_resync"})),
                                        event => Ok(event),
                                    },
                                    None => std::future::pending().await,
                                }
                            }=>{
                                let event: Value = event?;
                                timeout(self.config.request_timeout,write_frame(&mut writer,&json!({"jsonrpc":"2.0","method":"service.event","params":event})))
                                    .await.map_err(|_|failure("client_write_timeout"))??;
                            },
                            event=self.receive_event(receiver)=>{
                                let event=event?;
                                timeout(self.config.request_timeout,write_frame(&mut writer,&json!({"jsonrpc":"2.0","method":"service.event","params":event})))
                                    .await.map_err(|_|failure("client_write_timeout"))??;
                            }
                        }
                    } else {
                        break frame.await?;
                    }
                }
            };
            let parsed = serde_json::from_value::<Request>(message);
            let request = match parsed {
                Ok(r)
                    if r.jsonrpc == "2.0"
                        && (r.id.is_string() || r.id.is_i64() || r.id.is_u64()) =>
                {
                    r
                }
                _ => return Err(failure("invalid_request")),
            };
            if request.method == "native.history.follow" {
                return self
                    .serve_history_follow(reader, writer, request.id, request.params, first_request)
                    .await;
            }
            first_request = false;
            // A paired phone's owner-moment subscription holds the rest of this connection.
            if request.method == "notifications.subscribe" && request.params == json!({}) {
                self.accepting()?;
                let moments = self.notifier.moments();
                timeout(
                    self.config.request_timeout,
                    write_frame(
                        &mut writer,
                        &json!({"jsonrpc":"2.0","id":request.id,"result":{"subscribed":true}}),
                    ),
                )
                .await
                .map_err(|_| failure("client_write_timeout"))??;
                return self.serve_moments(reader, writer, moments).await;
            }
            let stopping = request.method == "service.stop" && request.params == json!({});
            let workspace_start =
                request.method == "workspace" && request.params["operation"] == "tasks.start";
            let probe =
                workspace_protocol::mcp_marketplace::is_probe(&request.method, &request.params);
            let probe_deadline = probe.then(|| {
                tokio::time::Instant::now() + workspace_protocol::mcp_marketplace::SERVICE_BUDGET
            });
            let result = match request.method.as_str() {
                // The remote tunnel allowlists ordinary service.subscribe only.
                "service.subscribe.code" if request.params == json!({}) => {
                    self.accepting()?;
                    subscription = Some(self.subscribe());
                    code_events = Some(self.code_lsp.subscribe());
                    Ok(json!({"subscribed":true}))
                }
                "service.subscribe" if request.params == json!({}) => {
                    self.accepting()?;
                    subscription = Some(self.subscribe());
                    Ok(json!({"subscribed":true}))
                }
                "askpass.answer"
                    if !self.seeded_native
                        && matches!(origin, native_askpass::saved::Origin::Phone(_)) =>
                {
                    self.accepting()?;
                    native_askpass::answer_request_from(request.params, origin)
                }
                "askpass.remember" | "askpass.useSaved" | "askpass.forget" => {
                    self.accepting()?;
                    if self.seeded_native {
                        Err(failure("seeded_native_operation_unavailable"))
                    } else {
                        use std::os::fd::AsFd;
                        let caller = reader.as_ref().as_fd().try_clone_to_owned()?;
                        native_askpass::saved::request(
                            self.clone(),
                            &request.method,
                            request.params,
                            origin,
                            caller,
                        )
                        .await
                    }
                }
                _ if probe
                    || workspace_protocol::read::owner_accept_request(
                        &request.method,
                        &request.params,
                    ) =>
                {
                    tokio::select! {
                        biased;
                        closed = wait_for_accept_disconnect(&reader) => {
                            closed?;
                            return Ok(());
                        }
                        result = Box::pin(self.dispatch(&request.method, request.params)) => result,
                    }
                }
                // Keep the largest RPC future out of every connection frame.
                _ => Box::pin(self.dispatch(&request.method, request.params)).await,
            };
            if stopping && result.is_ok() && !self.stopping.swap(true, Ordering::SeqCst) {
                // Shutdown belongs to the service, even if the requester disappears
                // before receiving its acknowledgement. Refuse new work immediately.
                let service = self.clone();
                tokio::spawn(async move {
                    let _ = service.finish_stop().await;
                });
            }
            let response = match result {
                Ok(value) => json!({"jsonrpc":"2.0","id":request.id,"result":value}),
                Err(error) => {
                    let error = if let Some(d) = local::storage_diagnostic(&error) {
                        json!({"code":-32000,"message":d.message,
                            "data":{"kind":"project_store","reason":d.reason,"retryable":d.retryable}})
                    } else {
                        let reason = error.to_string();
                        let message = match (workspace_start, reason.as_str()) {
                            (true, "project_branch_changed") => Some(
                                "The project folder is no longer on the saved working branch. Switch back or edit the draft to use the current branch.",
                            ),
                            (true, "worktree_git_required") => Some(
                                "A separate worktree needs a Git repository. Initialize Git or choose Project folder.",
                            ),
                            (true, "worktree_head_unborn") => Some(
                                "A separate worktree needs a commit. Make the first commit or choose Project folder.",
                            ),
                            (true, "worktree_branch_unavailable") => Some(
                                "The selected local branch changed or is unavailable. Refresh and retry, or edit the task’s working folder.",
                            ),
                            (true, "worktree_branch_occupied") => Some(
                                "The selected branch is already checked out. Free that branch or edit the task’s working folder.",
                            ),
                            (true, "worktree_git_unavailable") => Some(
                                "Git is not available. Install Git or choose Project folder.",
                            ),
                            _ => None,
                        };
                        match message {
                            Some(message) => json!({"code":-32000,"message":message,
                                "data":{"kind":"worktree_start","reason":reason}}),
                            None => json!({"code":-32000,"message":reason}),
                        }
                    };
                    json!({"jsonrpc":"2.0","id":request.id,"error":error})
                }
            };
            let reply_deadline = probe_deadline
                .unwrap_or_else(|| tokio::time::Instant::now() + self.config.request_timeout);
            tokio::time::timeout_at(reply_deadline, write_frame(&mut writer, &response))
                .await
                .map_err(|_| failure("client_write_timeout"))??;
            if stopping {
                return Ok(());
            }
        }
    }
    async fn dispatch(&self, method: &str, params: Value) -> io::Result<Value> {
        self.accepting()?;
        if self.seeded_native && !seeded_native_request(method, &params) {
            return Err(failure("seeded_native_operation_unavailable"));
        }
        match method {
            "service.status" if params == json!({}) => Ok(self.status().await),
            "releaseQualification.status"
            | "releaseQualification.artifact"
            | "releaseQualification.log" => {
                let request: native_runtime::release_qualification::TaskRequest =
                    serde_json::from_value(params).map_err(|_| failure("invalid_params"))?;
                let runtime = self
                    .state
                    .lock()
                    .await
                    .native
                    .get(&request.project_id)
                    .cloned();
                let Some(runtime) = runtime else {
                    return Err(self.inactive(&request.project_id).await);
                };
                runtime.release_qualification_status(request, method).await
            }
            "releaseQualification.run" => {
                let request: native_runtime::release_qualification::RunRequest =
                    serde_json::from_value(params).map_err(|_| failure("invalid_params"))?;
                let project = request.project_id.clone();
                let runtime = self.state.lock().await.native.get(&project).cloned();
                let Some(runtime) = runtime else {
                    return Err(self.inactive(&project).await);
                };
                let result = runtime.run_release_qualification(request).await;
                self.notifier.touch(&project);
                result
            }
            "service.stop" if params == json!({}) => Ok(json!({"outcome":"stop_requested"})),
            "service.capabilities" if params == json!({}) => Ok(
                json!({"channel":workspace_protocol::channel::current().name,"application":workspace_protocol::channel::current().title,"methods":["native.query","native.board","native.board.snapshot","native.history.follow","service.status","service.capabilities","service.subscribe","service.subscribe.code","sidebar.read","sidebar.markSeen","projectRelease.propose","projectRelease.show","projectRelease.approve","projectRelease.run","projectRelease.status","service.stop","projects.list","projects.register","projects.rename","projects.remove","projects.activate","projects.status","workspace","executions.cancel","executions.prompt","executions.control","machine.call","directories.search","directories.cancel","terminal.open","terminal.read","terminal.write","terminal.resize","terminal.close","voice.settings","voice.setLanguage","voice.start","voice.download","voice.read","voice.stop","voice.cancel","remote.status","remote.enable","remote.pairing.start","remote.pairing.cancel","remote.pairing.decide","remote.devices.revoke","remote.relay.set","remote.sudo.set","askpass.list","askpass.answer","askpass.remember","askpass.useSaved","askpass.forget","owner_actions.list","owner_actions.act","notifications.report","notifications.opened","notifications.take","releaseQualification.run","releaseQualification.status","releaseQualification.artifact","releaseQualification.log"],"releaseQualificationProfiles":[cortex_core::lifecycle::release_qualification::PROFILE_ID],"machine":true,"nativeTaskDeltas":true,"permissions":false,"sessionOptions":false,
                    "taskWorktrees":true,"resultQa":true,"backgroundGitFetch":true,"codeLsp":true,"pasteProjectFile":true,"codeLspDevOverrides":workspace_protocol::channel::current().is_dev()}),
            ),
            "sidebar.read" | "sidebar.markSeen" => self.sidebar(method, params).await,
            method if method.starts_with("projectRelease.") => {
                self.project_release_call(method, params).await
            }
            "projects.list" if params == json!({}) => Ok(self.projects().await),
            "projects.register" => {
                let p: Registration =
                    serde_json::from_value(params).map_err(|_| failure("invalid_params"))?;
                if p.new_folder {
                    self.register_new_folder(&p.root, &p.display_name).await
                } else {
                    self.register_folder(&p.root, &p.display_name, p.create)
                        .await
                }
            }
            method if method.starts_with("directories.") => {
                let request = workspace_protocol::directories::parse(method, params)
                    .map_err(|_| failure("invalid_directory_search"))?;
                self.directories(request).await
            }
            "projects.rename" => {
                let p: Rename =
                    serde_json::from_value(params).map_err(|_| failure("invalid_params"))?;
                self.rename(&p.project_id, &p.display_name).await
            }
            "projects.remove" => {
                let p: Removal =
                    serde_json::from_value(params).map_err(|_| failure("invalid_params"))?;
                if !p.confirmed {
                    return Err(failure("confirmation_required"));
                }
                self.remove(&p.project_id).await
            }
            "projects.activate" | "projects.status" => {
                let p: ProjectParam =
                    serde_json::from_value(params).map_err(|_| failure("invalid_params"))?;
                match method {
                    "projects.activate" => self.activate(&p.project_id).await,
                    _ => self.project_status(&p.project_id).await,
                }
            }
            // Owner password prompts for `sudo` in host commands (`native_askpass`). Never
            // logged; the answer moves straight to the waiting helper.
            "askpass.list" if params == json!({}) => Ok(self.sudo_prompts().await),
            "askpass.answer" => native_askpass::answer_request(params),
            // Owner actions (`native_owner_actions`): list the open ones, act on one. A pasted
            // token moves straight to the CLI's stdin and is never logged.
            method if method.starts_with("owner_actions.") => {
                self.owner_actions_call(method, params).await
            }
            // Owner-only: the remote tunnel's policy refuses every `remote.*` method.
            method if method.starts_with("remote.") => {
                let _authority = if matches!(
                    method,
                    "remote.enable" | "remote.devices.revoke" | "remote.sudo.set"
                ) {
                    Some(self.remote_authority.write().await)
                } else {
                    None
                };
                remote::call(self.remote.get(), method, params).await
            }
            method if method.starts_with("voice.") => {
                let request = workspace_protocol::voice::parse(method, params)
                    .map_err(|_| failure("invalid_voice_request"))?;
                self.voice.lock().await.call(&self.config, request).await
            }
            method if method.starts_with("terminal.") => {
                let request = workspace_protocol::terminal::parse(method, params)
                    .map_err(|_| failure("invalid_terminal_request"))?;
                let project = match &request {
                    workspace_protocol::terminal::Request::Open(p) => &p.project_id,
                    workspace_protocol::terminal::Request::Read(p) => &p.project_id,
                    workspace_protocol::terminal::Request::Write(p) => &p.project_id,
                    workspace_protocol::terminal::Request::Resize(p) => &p.project_id,
                    workspace_protocol::terminal::Request::Close(p) => &p.project_id,
                };
                // Hold registry ownership through the operation to serialize removal/open.
                let state = self.state.lock().await;
                let project = project.clone();
                let root = &state
                    .projects
                    .iter()
                    .find(|p| p.project_id == project)
                    .ok_or_else(|| failure("project_not_found"))?
                    .canonical_root;
                let mut terminals = self.terminals.lock().await;
                self.accepting()?;
                terminals.call(&project, root, request).await
            }
            "native.query" | "native.board" => self.native_query(params).await,
            "native.board.snapshot" => self.native_board_snapshot(params).await,
            "workspace" => self.workspace(params).await,
            "executions.control" => self.control_execution(params).await,
            "executions.cancel" => {
                let p: ExecutionParam =
                    serde_json::from_value(params).map_err(|_| failure("invalid_params"))?;
                self.cancel_execution(&p.project_id, &p.execution_id).await
            }
            "executions.prompt" => {
                let p: PromptParam =
                    serde_json::from_value(params).map_err(|_| failure("invalid_params"))?;
                self.prompt_execution(
                    &p.project_id,
                    &p.execution_id,
                    &p.text,
                    p.request_id.as_deref(),
                    p.attachments,
                )
                .await
            }
            "machine.call" => {
                // An owner action on the board (accept, close, a sprint control) can resolve an
                // owner moment without a runtime event; the notifier reads that project again.
                let project = matches!(
                    params["op"].as_str(),
                    Some("product.task" | "product.sprint" | "product.integrate")
                )
                .then(|| params["projectId"].as_str().map(str::to_owned))
                .flatten();
                let call = serde_json::from_value(params).map_err(|_| failure("invalid_params"))?;
                let reply = self.machine(call).await;
                if let Some(project) = project {
                    self.notifier.touch(&project);
                }
                reply
            }
            method if method.starts_with("notifications.") => {
                self.notifications_call(method, params).await
            }
            _ => Err(failure("unsupported_method")),
        }
    }
}
// The normal socket also exposes helpers that do not use NativeRoutes (for example
// Settings refresh, side chat, generated titles, and release qualification). Only
// admit fixture registration, browsing, and draft/start through the refusing runtime.
fn seeded_native_request(method: &str, params: &Value) -> bool {
    match method {
        "service.status"
        | "service.capabilities"
        | "service.stop"
        | "projects.list"
        | "projects.register"
        | "projects.activate"
        | "projects.status"
        | "native.query"
        | "native.board"
        | "native.board.snapshot"
        | "sidebar.read"
        | "sidebar.markSeen"
        | "directories.search"
        | "directories.cancel" => true,
        "workspace" => matches!(
            params["operation"].as_str(),
            Some(
                "capabilities.get"
                    | "tasks.create"
                    | "tasks.start"
                    | "decisions.list"
                    | "decisions.get"
                    | "history.page"
                    | "reports.read"
            )
        ),
        "machine.call" => matches!(
            params["op"].as_str(),
            Some(
                "overview"
                    | "workflow.describe"
                    | "config.read"
                    | "product.read"
                    | "product.board"
                    | "product.facts"
                    | "workers"
                    | "repo.file"
                    | "repo.list"
                    | "repo.skills"
                    | "task.diff"
                    | "repo.snapshot"
            )
        ),
        _ => false,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    jsonrpc: String,
    id: Value,
    method: String,
    params: Value,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Registration {
    root: PathBuf,
    display_name: String,
    #[serde(default)]
    create: bool,
    #[serde(default)]
    new_folder: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Rename {
    project_id: String,
    display_name: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Removal {
    project_id: String,
    confirmed: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProjectParam {
    project_id: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExecutionParam {
    project_id: String,
    execution_id: String,
}
fn empty_attachments() -> Value {
    json!([])
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PromptParam {
    project_id: String,
    execution_id: String,
    text: String,
    #[serde(default = "empty_attachments")]
    attachments: Value,
    #[serde(default)]
    request_id: Option<String>,
}
