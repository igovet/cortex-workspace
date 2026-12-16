//! Native session composition. Desktop activation does not select this host yet.
//! One StoreExecutor owns its project lease; never compose it beside a child scheduler.
mod coordinator_delivery;
mod coordinator_resume;
#[path = "native_worker_question.rs"]
pub(super) mod worker_question;
#[cfg(test)]
#[path = "native_worktree_execution_tests.rs"]
mod worktree_execution_tests;
use cortex_core::{
    channels::{self, Credential, Identity, Principal},
    error::PromptFailure,
    lifecycle::{
        self,
        completion::EvidenceSnapshot,
        domain,
        runtime::{RuntimeAction, RuntimeRequest},
        waits,
    },
    observability::{Category, Outcome, Scope},
    ownership::OwnerEpoch,
    ports::ProcessObservation,
    scheduler::{self, Reservation, ReservationKind},
    store::executor::StoreExecutor,
    CoreError, CoreResult, ProjectKey, TaskState,
};
use cortex_engine::{
    broker::Broker,
    engine::{Engine, Event, PermissionDecision, PermissionPolicy, Session},
    environment::{EngineKind, LaunchSpec},
    gateway::{Channel, Credentials, Gateway, GatewayCore},
    Error, FutureResult,
};
use rusqlite::OptionalExtension;
use serde_json::{json, Value};
use std::{path::PathBuf, sync::Arc, time::Duration};

/// Durable, secret-free record of each optional external server this session
/// runs without: the configured name and a stable reason code.
async fn record_withheld(
    executor: &Arc<StoreExecutor>,
    credential: &Credential,
    withheld: &[crate::native_mcp::Withheld],
) -> CoreResult<()> {
    if withheld.is_empty() {
        return Ok(());
    }
    let c = credential.clone();
    let rows = withheld
        .iter()
        .map(|w| (w.server.clone(), w.reason))
        .collect::<Vec<_>>();
    receive(executor.write(move |db| {
        let i = channels::authenticate(db, &c.channel_id, c.secret(), false)?;
        for (server, reason) in &rows {
            lifecycle::event_tx(
                db,
                &i.task,
                "NATIVE_EXTERNAL_MCP_WITHHELD",
                json!({"channel_id":c.channel_id,"server":server,"reason":reason}),
            )?;
        }
        Ok(())
    })?)
    .await
}
/// The refusal of a managed worker start whose failure ended only its own attempt
/// (`NATIVE_SESSION_START_FAILED` with `scope: assignment`). The caller consumes it like
/// any other worker ending; it never stops the task driver or the worker's siblings.
pub(crate) const WORKER_START_FAILED: &str = "native_worker_start_failed";
/// One failed session start attempt, as `record_start_failure` retains it.
struct StartFailure {
    attempt: u32,
    phase: &'static str,
    error: String,
    role: String,
    engine: &'static str,
    /// The task stop code for a final failure; `None` for an attempt that starts once more.
    blocker: Option<&'static str>,
    /// A static, secret-free refusal detail (the invalid launch field and its reason) for a
    /// failure that has no engine process diagnostics, so the event is never opaque.
    detail: Option<Value>,
    diagnostics: Option<cortex_engine::engine::DiagnosticSnapshot>,
    /// Withheld servers no event records yet (final failure only).
    withheld: Vec<(String, &'static str)>,
    /// A worker start failure that ends only its own attempt (`scope: assignment`):
    /// the task, its other workers and their commands keep running.
    isolated: bool,
}
/// `NATIVE_SESSION_START_RETRIED` for a first attempt that starts once more,
/// `NATIVE_SESSION_START_FAILED` for the final one. When an engine process ran,
/// its exit status, transport close reason and stderr size go into the event and
/// its bounded, redacted stderr tail into a private file next to the task's
/// other runtime files, which the event names with its digest. A file that
/// cannot be written is reported in the event, never silently omitted, and
/// never stops the failure from being recorded.
async fn record_start_failure(
    executor: &Arc<StoreExecutor>,
    credential: &Credential,
    failure: StartFailure,
) -> CoreResult<()> {
    let channel = credential.channel_id.clone();
    receive(executor.publication(move |store| {
        let task = store.session_diagnostic_task(&channel)?;
        let diagnostics = failure.diagnostics.as_ref().map(|d| {
            let mut v = json!({"exit":d.exit,"exited_unprompted":d.exited_unprompted,
                "transport_close":d.transport_close,"stderr_bytes":d.stderr_bytes});
            match write_start_diagnostics(store, &task, &channel, &failure, d) {
                Ok((file, sha256, bytes)) => {
                    v["file"] = json!(file);
                    v["sha256"] = json!(sha256);
                    v["file_bytes"] = json!(bytes);
                }
                Err(e) => v["file_error"] = json!(e.code()),
            }
            v
        });
        let diagnostics = diagnostics.or_else(|| failure.detail.clone().map(|d| json!({"refusal": d})));
        store.write(|db| {
            let mut payload = json!({"channel_id":channel,"phase":failure.phase,"error":failure.error,
                "attempt":failure.attempt,"role":failure.role,"engine":failure.engine,"diagnostics":diagnostics});
            let kind = match failure.blocker {
                Some(blocker) => {
                    for (server, reason) in &failure.withheld {
                        lifecycle::event_tx(
                            db,
                            &task,
                            "NATIVE_EXTERNAL_MCP_WITHHELD",
                            json!({"channel_id":channel,"server":server,"reason":reason}),
                        )?;
                    }
                    payload["blocker"] = json!(blocker);
                    if failure.isolated {
                        payload["scope"] = json!("assignment");
                    }
                    "NATIVE_SESSION_START_FAILED"
                }
                None => "NATIVE_SESSION_START_RETRIED",
            };
            lifecycle::event_tx(db, &task, kind, payload)?;
            Ok(())
        })
    })?)
    .await
}
/// How long a connection stays out of route selection after the engine offered none
/// of the restricted modes a session needs. The refusal is deterministic for that
/// engine build, so the next start must not repeat it on the same connection; the
/// hold lapses after this window (or when the connection is replaced) and the next
/// start probes the engine's modes again.
const RESTRICTED_MODE_HOLD_MINUTES: i64 = 15;

/// Record that `connection` cannot start a session in the restricted mode this role
/// needs, as an availability hold (`ROUTE_UNAVAILABLE`), so automatic routing moves to
/// a compatible connection at once instead of relaunching the same incompatible one.
/// Applies to coordinator and worker starts alike; a transient transport failure never
/// records it.
async fn record_restricted_mode_hold(
    executor: &Arc<StoreExecutor>,
    credential: &Credential,
    connection: &str,
    engine: &str,
    model: &str,
    role: &str,
) -> CoreResult<()> {
    let channel = credential.channel_id.clone();
    let (connection, engine, model, role) = (
        connection.to_owned(),
        engine.to_owned(),
        model.to_owned(),
        role.to_owned(),
    );
    receive(executor.write(move |db| {
        let task: String = db.query_row(
            "SELECT task_id FROM trusted_channels WHERE channel_id=?",
            [&channel],
            |r| r.get(0),
        )?;
        let expires_at: String = db.query_row(
            "SELECT strftime('%Y-%m-%dT%H:%M:%SZ','now',?)",
            [format!("+{RESTRICTED_MODE_HOLD_MINUTES} minutes")],
            |r| r.get(0),
        )?;
        let observed_at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64);
        lifecycle::event_tx(
            db,
            &task,
            "ROUTE_UNAVAILABLE",
            json!({
                "connection_id":connection,"engine":engine,"observed_model":model,
                "reason":"restricted_mode_unavailable","role":role,"channel_id":channel,
                "observed_at_ms":observed_at_ms,"expires_at":expires_at,
            }),
        )?;
        Ok(())
    })?)
    .await
}
/// Writes `<store>/<task>/.native-diagnostics/<channel>-start-<attempt>.log`
/// (0600, never replaced). Returns its name, SHA-256 and size.
fn write_start_diagnostics(
    store: &cortex_core::store::Store,
    task: &str,
    channel: &str,
    failure: &StartFailure,
    d: &cortex_engine::engine::DiagnosticSnapshot,
) -> CoreResult<(String, String, usize)> {
    use sha2::{Digest, Sha256};
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    if channel.is_empty()
        || !channel
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        || task.is_empty()
        || task.contains(['/', '\0'])
        || task == "."
        || task == ".."
    {
        return Err(CoreError::Refused("invalid_channel"));
    }
    let task_dir = store.key().directory().join(task);
    cortex_core::store::locks::private_directory(&task_dir, true)?;
    let dir = task_dir.join(".native-diagnostics");
    cortex_core::store::locks::private_directory(&dir, true)?;
    let name = format!("{channel}-start-{}.log", failure.attempt);
    let body = format!(
        "engine: {}\nrole: {}\nattempt: {}\nphase: {}\nerror: {}\nexit: {}\nexited_unprompted: {}\n\
         transport_close: {}\nstderr_bytes: {}\nstderr_tail (redacted, at most {} bytes):\n{}\n",
        failure.engine,
        failure.role,
        failure.attempt,
        failure.phase,
        failure.error,
        d.exit.as_deref().unwrap_or("unknown"),
        d.exited_unprompted,
        d.transport_close.unwrap_or("open"),
        d.stderr_bytes,
        cortex_engine::engine::STDERR_TAIL,
        d.stderr_tail,
    );
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir.join(&name))?;
    file.write_all(body.as_bytes())?;
    file.sync_all()?;
    std::fs::File::open(&dir)?.sync_all()?;
    Ok((
        name,
        format!("{:x}", Sha256::digest(body.as_bytes())),
        body.len(),
    ))
}
/// Owner-visible timeline note for each withheld server, bound to this exact
/// engine session like any other display-only activity row.
async fn note_withheld(
    executor: &Arc<StoreExecutor>,
    credential: &Credential,
    session: &str,
    engine: EngineKind,
    withheld: &[crate::native_mcp::Withheld],
) -> CoreResult<()> {
    for w in withheld {
        let update = json!({"sessionId":session,"update":{"sessionUpdate":"tool_call",
            "toolCallId":format!("cortex-external-mcp-withheld:{}", w.server),
            "title":format!("External MCP server {} was not attached ({}{}); this session continues without it", w.server, w.reason, w.detail.as_ref().map(|d| format!(": {d}")).unwrap_or_default()),
            "kind":"other","status":"failed"}});
        crate::native_activity::record(executor, credential, session, engine, update).await?;
    }
    Ok(())
}
/// The engine's own display name for the model a session runs on, read from the model option the
/// engine advertised (the same list `session/new` returned). An alias entry such as the Claude
/// adapter's `default` is named "Default (recommended)" and describes the concrete model it
/// resolves to ("Opus 5.5"): that reads "Default (Opus 5.5)". None when the engine names nothing
/// better than the id.
pub(crate) fn model_label(options: &Value, model: &str) -> Option<String> {
    fn find<'a>(list: &'a Value, model: &str) -> Option<&'a Value> {
        list.as_array()?.iter().find_map(|o| {
            if o["value"] == model {
                Some(o)
            } else {
                find(&o["options"], model)
            }
        })
    }
    let option = options
        .as_array()?
        .iter()
        .find(|o| o["id"] == "model" || o["category"] == "model")?;
    let entry = find(&option["options"], model)?;
    let name = entry["name"]
        .as_str()
        .map(str::trim)
        .filter(|n| !n.is_empty() && *n != model)?;
    let description = entry["description"]
        .as_str()
        .map(str::trim)
        .filter(|d| !d.is_empty() && d.chars().count() <= 40 && !d.contains('\n') && *d != name);
    let alias = name.to_ascii_lowercase().starts_with("default");
    Some(match description {
        Some(d) if alias => format!("Default ({d})"),
        _ => name.to_owned(),
    })
}
/// The brief as JSON text with the coordinator's context and the predecessor
/// digest first, in that fixed order, then every other field in key order. The
/// leading part is stable across the retries and refills of one node, which keeps
/// a provider's prompt-cache prefix intact.
pub(crate) fn ordered_prompt(brief: &Value) -> String {
    let Some(fields) = brief.as_object() else {
        return brief.to_string();
    };
    let lead = ["coordinator_context", "predecessor_digest"];
    let mut text = String::from("{");
    for key in lead {
        if let Some(value) = fields.get(key) {
            text.push_str(&format!("{}:{},", Value::from(key), value));
        }
    }
    let rest: serde_json::Map<String, Value> = fields
        .iter()
        .filter(|(k, _)| !lead.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let rest = Value::Object(rest).to_string();
    text.push_str(&rest[1..]);
    text
}

fn engine_error(_: CoreError) -> Error {
    Error::Forbidden
}
async fn receive<T>(reply: tokio::sync::oneshot::Receiver<CoreResult<T>>) -> CoreResult<T> {
    reply
        .await
        .map_err(|_| CoreError::Refused("session_host_closed"))?
}
fn view(i: &Identity) -> Channel {
    Channel {
        task: i.task.clone(),
        attempt: i.attempt.clone(),
        owner_epoch: i.epoch as u64,
        principal: i.principal.clone(),
        role: i.role.clone(),
        profile: i.profile.clone(),
        stage: i.stage.clone(),
    }
}
fn same(i: &Identity, c: &Channel) -> bool {
    i.task == c.task
        && i.attempt == c.attempt
        && i.epoch as u64 == c.owner_epoch
        && i.principal == c.principal
        && i.role == c.role
        && i.profile == c.profile
        && i.stage == c.stage
}
/// Trusted in-process surface, not model/desktop JSON authority. The embedding
/// service must validate installed routes/accounts and qualified instructions.
/// Optional trusted owner-client decision transport. Core still authenticates
/// the exact task/channel/session before and after the asynchronous decision.
pub trait ClientPermissions: Send + Sync {
    fn decide<'a>(
        &'a self,
        session: &'a str,
        request: &'a Value,
    ) -> FutureResult<'a, PermissionDecision>;
}
#[cfg(feature = "test-observations")]
type ProjectReadObserver = Arc<dyn Fn(&str) + Send + Sync>;

type WorkerStops = Arc<
    tokio::sync::Mutex<
        std::collections::HashMap<
            String,
            (
                tokio::sync::watch::Sender<bool>,
                tokio::sync::watch::Receiver<bool>,
            ),
        >,
    >,
>;

#[cfg(test)]
pub(super) type ReviewPacketBarrier = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

pub struct NativeHost {
    pub(super) workspace_state: Option<PathBuf>,
    pub(super) mcp: crate::native_mcp::Registry,
    pub(super) routes: std::sync::RwLock<Option<Arc<dyn crate::native_runtime::NativeRoutes>>>,
    pub(super) permissions: std::sync::RwLock<Option<Arc<dyn ClientPermissions>>>,
    pub(super) executor: Arc<StoreExecutor>,
    pub(super) root: PathBuf,
    pub(super) driver: tokio::sync::Mutex<()>,
    pub(super) shutdown: tokio::sync::watch::Sender<bool>,
    pub(super) verification_running: std::sync::Mutex<std::collections::HashSet<String>>,
    pub(super) commands: crate::native_commands::Running,
    pub(super) worker_stops: WorkerStops,
    pub(super) capacity_changed: Arc<tokio::sync::Notify>,
    pub(super) dependency_changed: Arc<tokio::sync::Notify>,
    pub(super) route_holds: Arc<crate::native_route_hold::Holds>,
    pub(super) guidance_changed: Arc<tokio::sync::Notify>,
    #[cfg(feature = "test-observations")]
    project_read_observer: std::sync::RwLock<Option<ProjectReadObserver>>,
    #[cfg(test)]
    pub(super) guidance_read_busy: Arc<tokio::sync::Notify>,
    #[cfg(test)]
    pub(super) guidance_read_idle: Arc<tokio::sync::Notify>,
    #[cfg(test)]
    pub(super) guidance_question_wait: tokio::sync::Notify,
    #[cfg(test)]
    pub(super) refill_busy_faults: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    pub(super) review_packet_barrier: std::sync::Mutex<Option<ReviewPacketBarrier>>,
    // Set to None before sharing the host to opt in to resource admission.
    #[cfg(test)]
    pub(super) fixture_engine_startup: Option<tokio::sync::Semaphore>,
    #[cfg(test)]
    pub(super) fixture_worker_available_kib: std::sync::atomic::AtomicU64,
}
impl NativeHost {
    /// Test-only observation inside the regular file capture lane.
    #[doc(hidden)]
    #[cfg(feature = "test-observations")]
    pub fn bind_project_read_observer(&self, observer: ProjectReadObserver) {
        *self.project_read_observer.write().unwrap() = Some(observer);
    }

    pub(super) async fn execution_checkout(
        &self,
        task: &str,
        owner: &OwnerEpoch,
    ) -> CoreResult<cortex_core::workspace::worktrees::ExecutionCheckout> {
        self.execution_checkout_for(task, owner, None).await
    }

    async fn execution_checkout_for(
        &self,
        task: &str,
        owner: &OwnerEpoch,
        assignment: Option<&str>,
    ) -> CoreResult<cortex_core::workspace::worktrees::ExecutionCheckout> {
        let task = task.to_owned();
        let owner = owner.clone();
        let assignment = assignment.map(str::to_owned);
        receive(self.executor.publication(move |store| {
            cortex_core::workspace::worktrees::resolve_for_assignment(
                store,
                &task,
                &owner,
                assignment.as_deref(),
            )
        })?)
        .await
    }

    /// The trusted owner-client decision transport for native permission cards.
    pub fn bind_permissions(&self, provider: Arc<dyn ClientPermissions>) {
        *self.permissions.write().unwrap() = Some(provider);
    }
    /// Construct and finally drop outside a reactor: StoreExecutor joins its lanes.
    /// The owner fence is acquired before initialization, with no fallback on refusal.
    pub fn open(key: ProjectKey) -> CoreResult<Self> {
        Self::open_with_mcp(key, crate::native_mcp::Registry::default())
    }
    pub fn open_with_mcp(key: ProjectKey, mcp: crate::native_mcp::Registry) -> CoreResult<Self> {
        Self::open_inner(key, mcp, false, false, None)
    }
    /// Desktop composition supplies the machine state location. It stays
    /// independent of the project key and the bound execution checkout.
    pub fn open_workspace(
        key: ProjectKey,
        mcp: crate::native_mcp::Registry,
        state: PathBuf,
    ) -> CoreResult<Self> {
        Self::open_inner(key, mcp, true, false, Some(state))
    }

    /// Only the service recovery composition may take over legacy tasks. The
    /// executor acquires both lifetime fences before opening the writable store.
    pub(crate) fn open_for_recovery(
        key: ProjectKey,
        mcp: crate::native_mcp::Registry,
    ) -> CoreResult<Self> {
        Self::open_inner(key, mcp, true, false, None)
    }
    /// Recovery open for one of several same-project incoming agents: the
    /// scheduler lease is handed over while no task is unfinished.
    pub(crate) fn open_shared_for_recovery(
        key: ProjectKey,
        mcp: crate::native_mcp::Registry,
    ) -> CoreResult<Self> {
        Self::open_inner(key, mcp, true, true, None)
    }
    fn open_inner(
        key: ProjectKey,
        mcp: crate::native_mcp::Registry,
        recover: bool,
        shared: bool,
        workspace_state: Option<PathBuf>,
    ) -> CoreResult<Self> {
        let root = key.checkout_root().to_owned();
        let home_store_enabled = key.store_root().is_some();
        let executor = Arc::new(if shared {
            StoreExecutor::open_shared(key)?
        } else if workspace_state.is_some() {
            // web-dev-seed populates its legacy SQLite fixture offline.
            if cfg!(debug_assertions)
                && key.channel() == cortex_core::StoreChannel::Dev
                && std::env::var_os("CORTEX_WEBDEV_FORMAT12_FIXTURE").as_deref()
                    == Some(key.root().as_os_str())
                && std::env::var_os("XDG_STATE_HOME").is_some_and(|state| {
                    std::path::Path::new(&state)
                        .parent()
                        .is_some_and(|run| run.join("projects/example") == key.root())
                })
            {
                StoreExecutor::open(key)?
            } else {
                StoreExecutor::open_workspace(key)?
            }
        } else {
            StoreExecutor::open(key)?
        });
        if home_store_enabled {
            executor
                .publication(|store| {
                    crate::native_store_policy::register_key(store.key());
                    Ok(())
                })?
                .blocking_recv()
                .map_err(|_| CoreError::Refused("session_host_closed"))??;
        }
        // No legacy task is silently adopted. A stopped legacy process does not
        // make its unfinished tasks native or prove that their effects settled.
        let legacy_active = !recover && executor.read(|db| {
            Ok(db.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_tasks t WHERE t.state NOT IN ('COMPLETED','CANCELLED','FAILED')
                 AND NOT EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=t.task_id AND e.type IN ('TASK_CREATED','NATIVE_TASK_ADOPTED')
                 AND json_extract(e.payload_json,'$.execution_host')='rust'))",
                [], |r| r.get::<_, bool>(0),
            )?)
        })?.blocking_recv().map_err(|_| CoreError::Refused("session_host_closed"))??;
        if legacy_active {
            return Err(CoreError::Refused("legacy_runtime_tasks_active"));
        }
        // No engine request outlives the process that held it: an owner decision
        // still open from an earlier run is withdrawn, never answered into the void.
        // A shared (ACP) store may have another live process; its decisions stay.
        if !shared {
            executor
                .publication(|store| store.reconcile_startup_questions())?
                .blocking_recv()
                .map_err(|_| CoreError::Refused("session_host_closed"))??;
        }
        Ok(Self {
            workspace_state,
            mcp,
            routes: std::sync::RwLock::new(None),
            permissions: std::sync::RwLock::new(None),
            executor,
            root,
            driver: tokio::sync::Mutex::new(()),
            shutdown: tokio::sync::watch::channel(false).0,
            verification_running: Default::default(),
            commands: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            worker_stops: Default::default(),
            capacity_changed: Arc::new(tokio::sync::Notify::new()),
            dependency_changed: Arc::new(tokio::sync::Notify::new()),
            route_holds: Default::default(),
            guidance_changed: Default::default(),
            #[cfg(feature = "test-observations")]
            project_read_observer: Default::default(),
            #[cfg(test)]
            guidance_read_busy: Default::default(),
            #[cfg(test)]
            guidance_read_idle: Default::default(),
            #[cfg(test)]
            guidance_question_wait: Default::default(),
            #[cfg(test)]
            refill_busy_faults: Default::default(),
            #[cfg(test)]
            review_packet_barrier: Default::default(),
            #[cfg(test)]
            fixture_engine_startup: Some(tokio::sync::Semaphore::new(2)),
            #[cfg(test)]
            fixture_worker_available_kib: std::sync::atomic::AtomicU64::new(u64::MAX),
        })
    }
    pub async fn create(
        &self,
        task: String,
        goal: String,
        owner: String,
    ) -> CoreResult<OwnerEpoch> {
        self.executor
            .owner_publication(move |store| {
                store.write(|db| {
                    let root = store.key().checkout_root();
                    store.bind_task_checkout(db)?;
                    if task.is_empty() || goal.trim().is_empty() {
                        return Err(CoreError::Refused("invalid_task"));
                    }
                    db.execute(
                        "INSERT INTO tasks VALUES (?,?,?)",
                        (&task, root.to_str(), cortex_core::now()),
                    )?;
                    let initial = lifecycle::domain::insert_started_task_tx(db, &task, &goal)?;
                    let epoch = cortex_core::ownership::acquire_tx(db, &task, &owner, None)?;
                    lifecycle::event_tx(
                        db,
                        &task,
                        "TASK_CREATED",
                        json!({"execution_host":"rust"}),
                    )?;
                    cortex_core::routing::snapshot_tx(db, &task, root)?;
                    lifecycle::event_tx(
                        db,
                        &task,
                        "TASK_STATE_CHANGED",
                        json!({"previous":"CREATED","state":initial}),
                    )?;
                    Ok(epoch)
                })
            })
            .await
    }
    /// Trusted desktop binding; no new owner, engine, or legacy-task adoption.
    pub async fn bind_workspace(
        &self,
        project: String,
        actor: String,
        draft: String,
        task: String,
        owner: OwnerEpoch,
    ) -> CoreResult<String> {
        receive(self.executor.publication(move |store| {
            cortex_core::workspace::bind_native_execution(
                store, &project, &actor, &draft, &task, &owner,
            )
        })?)
        .await
    }
    pub async fn owner_action(
        &self,
        task: String,
        owner: OwnerEpoch,
        key: String,
        action: RuntimeAction,
    ) -> CoreResult<Value> {
        // An owner selection is never runtime completion certification.
        if !matches!(
            action,
            RuntimeAction::Cancel { .. } | RuntimeAction::Interrupt | RuntimeAction::Pause { .. }
        ) {
            return Err(CoreError::Refused("owner_action_refused"));
        }
        receive(self.executor.write(move |db| {
            cortex_core::ownership::check_tx(db, &task, &owner)?;
            let actor = format!("native-owner:{}", owner.owner);
            let payload = json!({"action":action,"owner_epoch":owner.epoch});
            lifecycle::request_tx(db, &task, &actor, &key, "native_owner_action", &payload, || {
                let reply = lifecycle::runtime::execute_tx(db, &RuntimeRequest {
                    task:task.clone(),owner,key:key.clone(),action,evidence:EvidenceSnapshot::default(),
                })?;
                // Revocation shares the receipt: replay must not fence a new session.
                db.execute("UPDATE trusted_channels SET revoked_at=? WHERE task_id=? AND revoked_at IS NULL",
                    (cortex_core::now(), &task))?;
                Ok(reply)
            })
        })?)
        .await
    }
    pub async fn answer(
        &self,
        task: String,
        owner: OwnerEpoch,
        key: String,
        question: String,
        answer: String,
    ) -> CoreResult<Value> {
        receive(self.executor.write(move |db| {
            cortex_core::ownership::check_tx(db,&task,&owner)?;
            lifecycle::request_tx(db,&task,&owner.owner,&key,"native_answer",
                &json!({"question":question,"answer":answer,"epoch":owner.epoch}),|| {
                    Ok(json!({"recorded":waits::answer_tx(db,&task,&question,&answer,"text",None)?}))
                })
        })?).await
    }
    pub async fn state(&self, task: String) -> CoreResult<TaskState> {
        receive(
            self.executor
                .read_store(move |store| Ok(store.runtime_task_status(&task)?.0))?,
        )
        .await
    }
    /// Trusted reconciliation after a worker channel has been revoked or the
    /// service restarted. Reading a retained receipt never replays publication,
    /// restarts a worker or certifies its result.
    pub async fn result_receipt(
        &self,
        task: String,
        owner: OwnerEpoch,
        assignment: String,
        key: String,
    ) -> CoreResult<Option<Value>> {
        receive(self.executor.read_store(move |store| {
            store.native_result_receipt(&task, &owner, &assignment, &key)
        })?)
        .await
    }
    pub async fn dispatch(
        &self,
        task: String,
        owner: OwnerEpoch,
        who: SessionRole,
        route: SessionRoute,
    ) -> CoreResult<SessionDriver> {
        self.dispatch_with_wait(task, owner, who, route, None).await
    }

    pub(super) async fn dispatch_with_wait(
        &self,
        task: String,
        owner: OwnerEpoch,
        who: SessionRole,
        route: SessionRoute,
        wait: Option<WorkerLaunch>,
    ) -> CoreResult<SessionDriver> {
        self.dispatch_managed(task, owner, who, route, wait, None)
            .await
    }

    pub(super) async fn dispatch_managed(
        &self,
        task: String,
        owner: OwnerEpoch,
        who: SessionRole,
        mut route: SessionRoute,
        mut wait: Option<WorkerLaunch>,
        mut managed: Option<(&mut crate::native_route_hold::Attempt, LaunchInterrupts)>,
    ) -> CoreResult<SessionDriver> {
        use crate::native_route_hold::{Admission, LIMITED};
        if route.launch.cwd != self.root
            || route.connection.is_empty()
            || route.connection_limit == 0
            || route.instructions.trim().is_empty()
            || route.model.is_empty()
            || route.deadline.is_zero()
        {
            return Err(CoreError::Refused("invalid_session_route"));
        }
        let assignment = match &who {
            SessionRole::Worker { assignment } => Some(assignment.clone()),
            SessionRole::Coordinator
            | SessionRole::ActiveSteering
            | SessionRole::WorkerResults { .. }
            | SessionRole::PeerCoordination { .. }
            | SessionRole::OwnerDecision { .. }
            | SessionRole::Handoff { .. }
            | SessionRole::DependencyHandoff { .. }
            | SessionRole::SharedConflict { .. }
            | SessionRole::TechnicalRecovery { .. } => None,
        };
        let checkout = self
            .execution_checkout_for(&task, &owner, assignment.as_deref())
            .await?;
        let root = checkout.path().to_path_buf();
        let worktree = checkout.worktree.as_ref().map(|tree| tree.id.clone());
        let visual = if let Some(assignment) = &assignment {
            let (task, owner, assignment) = (task.clone(), owner.clone(), assignment.clone());
            let selected = receive(self.executor.read_store(move |store| {
                store.worker_visual_selection(&task, &owner, &assignment)
            })?)
            .await?;
            if let Some((revision, scope, paths)) = selected {
                let root = root.clone();
                Some(
                    tokio::task::spawn_blocking(move || {
                        crate::native_visual_evidence::collect(&root, revision, &scope, &paths)
                    })
                    .await
                    .map_err(|_| {
                        CoreError::Refused(crate::native_visual_evidence::UNAVAILABLE)
                    })??,
                )
            } else {
                None
            }
        } else {
            None
        };
        let engine_kind = route.launch.engine;
        if worktree.is_some() {
            // The engine starts in the selected checkout. The Cortex gateway still
            // binds every project operation to the assignment and its receipts.
            route.launch.cwd = root.clone();
        }
        let limit = route.connection_limit;
        let steering = matches!(who, SessionRole::ActiveSteering);
        let worker_results = match &who {
            SessionRole::WorkerResults {
                revision,
                after,
                through,
            } => Some((*revision, *after, *through)),
            _ => None,
        };
        let peer = match &who {
            SessionRole::PeerCoordination { through } => Some(*through),
            _ => None,
        };
        let decision = match &who {
            SessionRole::OwnerDecision { obstacle } => Some(obstacle.clone()),
            _ => None,
        };
        let handoff = match &who {
            SessionRole::Handoff { node } => Some(node.clone()),
            _ => None,
        };
        let dependency = match &who {
            SessionRole::DependencyHandoff {
                wait,
                snapshot,
                repair,
            } => Some((wait.clone(), snapshot.clone(), *repair)),
            _ => None,
        };
        let conflict = match &who {
            SessionRole::SharedConflict { conflict } => Some(conflict.clone()),
            _ => None,
        };
        let technical = match &who {
            SessionRole::TechnicalRecovery { request, action } => {
                Some((request.clone(), action.clone()))
            }
            _ => None,
        };
        let deciding = decision.is_some()
            || handoff.is_some()
            || peer.is_some()
            || dependency.is_some()
            || conflict.is_some()
            || technical.is_some()
            || worker_results.is_some();
        // Scoped turns share the task's engine history only. Each receives
        // its own principal and catalogue, with no ordinary planning authority.
        let main_coordinator = matches!(who, SessionRole::Coordinator)
            || technical.is_some()
            || worker_results.is_some();
        if let Some(wait) = &wait {
            wait.ticket.as_ref().unwrap().select(
                &route.connection,
                managed.as_ref().map(|(attempt, _)| attempt.key()),
            );
        }
        let slot_identity = (engine_kind.name(), route.model.clone());
        let slot_home = route.launch.native_home.clone();
        let limiter = crate::native_slots::limiter_of(&slot_home);
        let mut queued = false;
        let mut slot_wait = Duration::ZERO;
        let mut provider_wait: Option<String> = None;
        let hold_changed = &self.route_holds.changed;
        enum Decision<T> {
            Waiting(Option<crate::native_slots::Waiting>),
            MemoryWaiting,
            RecheckRoute,
            Reserved(T),
        }
        let memory_pressure = || {
            #[cfg(test)]
            if self.fixture_engine_startup.is_some() {
                return crate::native_resources::fixture_worker_memory_pressure(
                    self.fixture_worker_available_kib
                        .load(std::sync::atomic::Ordering::SeqCst),
                );
            }
            crate::native_resources::worker_memory_pressure()
        };
        let admitted = loop {
            let changed = self.capacity_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let route_wake = hold_changed.notified();
            tokio::pin!(route_wake);
            route_wake.as_mut().enable();
            if let Some(error) = managed
                .as_ref()
                .and_then(|(_, watches)| watches.interruption())
                .or_else(|| wait.as_ref().and_then(WorkerLaunch::interruption))
            {
                break Err(error);
            }
            let admission = managed.as_mut().map_or(Admission::Ready, |(attempt, _)| {
                let first = wait
                    .as_ref()
                    .is_none_or(|w| w.ticket.as_ref().unwrap().first_for_route(attempt.key()));
                attempt.admit(first)
            });
            let (reason, until) = match admission {
                Admission::Ready => (None, None),
                Admission::Waiting { reason, until } => (Some(reason), until),
            };
            if let Some(wait) = &wait {
                // A provider-held route must not head-of-line block another model
                // sharing its connection. The ticket keeps its original position.
                wait.ticket.as_ref().unwrap().set_held(reason.is_some());
            }
            if (steering || deciding) && reason.is_some() {
                break Err(CoreError::Refused(if deciding {
                    "owner_decision_route_held"
                } else {
                    "active_steering_route_held"
                }));
            }
            let wait_id = if reason.is_some() && provider_wait.is_none() {
                match crate::identity() {
                    Ok(id) => Some(id),
                    Err(_) => break Err(CoreError::Refused("native_wait_identity_unavailable")),
                }
            } else {
                provider_wait.clone()
            };
            let wait_id_for_tx = wait_id.clone();
            let already_waiting = provider_wait.is_some();
            let eligible = wait
                .as_ref()
                .is_none_or(|w| w.ticket.as_ref().unwrap().first_on(&route.connection));
            let memory_held =
                assignment.is_some() && eligible && reason.is_none() && memory_pressure().is_some();
            // Read settings outside the writer. Subscribe before trying the slot so
            // a release during the reservation transaction cannot be missed.
            let slot_wake = limiter.released();
            tokio::pin!(slot_wake);
            slot_wake.as_mut().enable();
            let slots = limiter.clone();
            let limits = (eligible && reason.is_none() && !memory_held).then(|| {
                crate::native_slots::limits_of(&slot_home, slot_identity.0, &slot_identity.1)
            });
            let interrupts = managed
                .as_ref()
                .map(|(_, w)| w.clone())
                .or_else(|| wait.as_ref().map(|w| w.interrupts.clone()));
            let model = route.model.clone();
            let gate = managed
                .as_ref()
                .map(|(attempt, _)| attempt.reservation_gate());
            let decision = decision.clone();
            let handoff = handoff.clone();
            let dependency = dependency.clone();
            let conflict = conflict.clone();
            let technical = technical.clone();
            let launch_checkout = worktree.clone();
            let launch_binding = (task.clone(), owner.clone(), assignment.clone());
            let connection = route.connection.clone();
            let result = receive(self.executor.publication(move |store| store.write(|db| {
                let (task, owner, assignment) = launch_binding;
                if let Some(assignment) = assignment.as_deref() {
                    cortex_core::workspace::worktrees::assignments::require_launch(db, &task, &owner, assignment, launch_checkout.as_deref())?;
                }
                let principal = match &assignment {
                    Some(assignment) => Principal::Worker { assignment },
                    None if steering => Principal::ActiveSteering,
                    None if worker_results.is_some() => {
                        let (revision, after, through) = worker_results.unwrap();
                        Principal::WorkerResults { revision, after, through }
                    }
                    None if technical.is_some() => {
                        let (request,action) = technical.as_ref().unwrap();
                        Principal::TechnicalRecovery { request, action }
                    },
                    None if conflict.is_some() => Principal::SharedConflict { conflict: conflict.as_deref().unwrap() },
                    None if dependency.is_some() => {
                        let (wait, snapshot, repair) = dependency.as_ref().unwrap();
                        Principal::DependencyHandoff { wait, snapshot, repair: *repair }
                    }
                    None if peer.is_some() => Principal::PeerCoordination { through: peer.unwrap() },
                    None => match (decision.as_deref(), handoff.as_deref()) {
                        (Some(obstacle), _) => Principal::OwnerDecision { obstacle },
                        (_, Some(node)) => Principal::Handoff { node },
                        (None, None) => Principal::Coordinator,
                    },
                };
                if let Some(interrupts) = &interrupts {
                    if let Some(error) = interrupts.interruption() {
                        return Err(error);
                    }
                    cortex_core::ownership::check_tx(db, &task, &owner)?;
                    if let Some(assignment) = assignment.as_deref() {
                        cortex_core::Store::check_worker_launch_tx(db, &task, assignment)?;
                    } else if handoff.is_some() || peer.is_some() || dependency.is_some() || conflict.is_some() || worker_results.is_some() {
                        // A local handoff is issued by the runtime pump while the task keeps
                        // EXECUTING (independent branches stay live); `issue_tx` verifies the
                        // exact open trigger.
                        if !db.query_row(
                            "SELECT EXISTS(SELECT 1 FROM runtime_tasks t WHERE task_id=? AND state='EXECUTING'
                             AND NOT EXISTS(SELECT 1 FROM task_stopped s WHERE s.task_id=t.task_id))",
                            [&task], |row| row.get::<_, bool>(0),
                        )? {
                            return Err(CoreError::Refused("native_task_interrupted"));
                        }
                    } else if !steering && decision.is_none() && technical.is_none() && !db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM runtime_tasks t WHERE task_id=? AND state IN ('PLANNING','RECONCILING')
                         AND NOT EXISTS(SELECT 1 FROM task_stopped s WHERE s.task_id=t.task_id))",
                        [&task], |row| row.get::<_, bool>(0),
                    )? {
                        return Err(CoreError::Refused("native_task_interrupted"));
                    }
                }
                if let Some(reason) = reason {
                    if !already_waiting {
                        lifecycle::event_tx(db, &task, "NATIVE_PROVIDER_ROUTE_WAITING", json!({
                            "wait_id":wait_id_for_tx, "assignment_ref":assignment, "owner_epoch":owner.epoch,
                            "reason":reason, "connection_id":connection, "model":model
                        }))?;
                    }
                    return Ok(Decision::Waiting(None));
                }
                if let (Some(_), Some(assignment)) = (&interrupts, assignment.as_deref()) {
                    let available = scheduler::worker_capacity_available(db, &task, &connection, limit)?;
                    if !available {
                        // No channel, provisioning intent or process exists for a waiter.
                        // A wait reopens (visibly) after an earlier one of this assignment ended.
                        if !capacity_wait_open(db, &task, assignment)? {
                            lifecycle::event_tx(db, &task, "NATIVE_WORKER_CAPACITY_WAITING", json!({
                                "assignment_ref":assignment,"reason":"waiting_for_engine_capacity","connection_id":connection,"limit":limit
                            }))?;
                        }
                    }
                    if !available {
                        return Ok(Decision::Waiting(None));
                    }
                }
                if memory_held {
                    return Ok(Decision::MemoryWaiting);
                }
                let Some(limits) = limits else {
                    // A predecessor still has priority on this connection.
                    return Ok(Decision::Waiting(None));
                };
                // A refusal may have landed since the async check. Re-enter the
                // wait loop with no channel or reservation if admission changed.
                let _route_admission = match &gate {
                    Some(gate) => match gate.lock_ready() {
                        Some(guard) => Some(guard),
                        None => return Ok(Decision::RecheckRoute),
                    },
                    None => None,
                };
                // Only an eligible launch may take a provider slot. Never keep
                // one while parked behind an earlier ticket or a route hold.
                let limits = limits?;
                let session_slot = match slots.try_session(&limits) {
                    Ok(slot) => slot,
                    Err(_) => {
                        if let Some(assignment) = assignment.as_deref() {
                            if !capacity_wait_open(db, &task, assignment)? {
                                lifecycle::event_tx(db, &task, "NATIVE_WORKER_CAPACITY_WAITING", json!({
                                    "assignment_ref":assignment,"reason":crate::native_slots::SLOT_REASON,
                                    "connection_id":connection,"model":model
                                }))?;
                            }
                        }
                        return Ok(Decision::Waiting(Some(slots.count_wait(limits))));
                    }
                };
                if technical.is_none() && conflict.is_none() {
                    if assignment.is_some() || lifecycle::domain::task_tx(db, &task)?.0 == cortex_core::TaskState::Reconciling {
                        cortex_core::deliverables::continue_tx(store, db, &task)?;
                    } else if !steering && decision.is_none() && worker_results.is_none() {
                        cortex_core::deliverables::require_available(store, db, &task)?;
                    }
                }
                let credential = match channels::issue_tx(db, &task, &owner, principal) {
                    // A previous turn can still be draining after its authority
                    // was revoked. Wait for process settlement before opening a
                    // scoped main channel, within its existing admission deadline.
                    Err(CoreError::Refused("session_already_provisioned"))
                        if (technical.is_some() || worker_results.is_some()) && interrupts.is_some() => return Ok(Decision::Waiting(None)),
                    other => other?,
                };
                let identity =
                    channels::authenticate(db, &credential.channel_id, credential.secret(), false)?;
                if worker_results.is_some() && identity.stage.as_deref() != Some("active_steering") {
                    return Err(CoreError::Refused("worker_results_not_current"));
                }
                cortex_engine::schema::catalogue(
                    &identity.role,
                    identity.profile.as_deref(),
                    identity.stage.as_deref(),
                )
                .map_err(|_| CoreError::Refused("unknown_session_role"))?;
                let mut instructions = crate::native_instructions::compose(
                    identity.profile.as_deref().unwrap_or("orchestrator"),
                    identity.stage.as_deref(),
                    engine_kind,
                )?;
                let competency_modules = if let Some(assignment) = &identity.assignment {
                    let modules = lifecycle::plan::assignment_competencies(db, &task, assignment)?;
                    crate::native_instructions::append_competencies(&mut instructions, &modules)?
                } else {
                    Vec::new()
                };
                let automatic = lifecycle::automatic::enabled(db, &task)?;
                if identity.role == "coordinator" {
                    // The no-stop policy holds for every task, not only Automatic ones.
                    instructions.push_str("\n\n");
                    instructions.push_str(lifecycle::automatic::COORDINATOR_NOTE);
                    if automatic {
                        instructions.push_str(" Have execution workers use Cortex project file tools for changes that must be included in the task's local finish.");
                    }
                } else if automatic && identity.stage.as_deref() == Some("execution") {
                    crate::native_instructions::append(&mut instructions, "\n\nAutomatic sprint: make the task's final file changes through Cortex project file tools so the runtime retains attributable write receipts. Do not stage or commit changes yourself; automatic finish only commits changes it can attribute to this task.");
                }
                let reservation = scheduler::reserve_tx(
                    db,
                    &Reservation {
                        task: &task,
                        connection: &connection,
                        assignment: identity.assignment.as_deref(),
                        attempt: &identity.attempt,
                        kind: if identity.role == "worker" {
                            ReservationKind::Worker
                        } else {
                            ReservationKind::Coordinator
                        },
                        connection_limit: limit,
                    },
                )?
                .ok_or(CoreError::Refused("engine_capacity_exhausted"))?;
                // The visible wait ends in the same transaction that reserves the slot.
                if let Some(assignment) = assignment.as_deref() {
                    if capacity_wait_open(db, &task, assignment)? {
                        lifecycle::event_tx(db, &task, "NATIVE_WORKER_CAPACITY_WAIT_ENDED", json!({
                            "assignment_ref":assignment,"outcome":"admitted","reservation_id":reservation
                        }))?;
                    }
                }
                if interrupts.is_some() {
                    // Also close an observational wait left by an earlier driver
                    // of this claim (for example on service restart).
                    let mut query = db.prepare(
                        "SELECT json_extract(e.payload_json,'$.wait_id') FROM runtime_events e
                         WHERE e.task_id=?1 AND e.type='NATIVE_PROVIDER_ROUTE_WAITING'
                         AND json_extract(e.payload_json,'$.assignment_ref') IS ?2
                         AND NOT EXISTS(SELECT 1 FROM runtime_events x WHERE x.task_id=e.task_id AND x.id>e.id
                           AND x.type='NATIVE_PROVIDER_ROUTE_WAIT_ENDED'
                           AND json_extract(x.payload_json,'$.wait_id')=json_extract(e.payload_json,'$.wait_id'))",
                    )?;
                    let waits = query.query_map((&task, &assignment), |row| row.get::<_, String>(0))?
                        .collect::<Result<Vec<_>, _>>()?;
                    for id in waits {
                        lifecycle::event_tx(db, &task, "NATIVE_PROVIDER_ROUTE_WAIT_ENDED", json!({
                            "wait_id":id, "outcome":"admitted", "reservation_id":reservation
                        }))?;
                    }
                }
                let shared_file_proposal = if let Some(assignment) = &assignment {
                    !cortex_core::scheduler::policy::proposal_scope(db, &task, assignment)?.is_empty()
                } else {
                    false
                };
                Ok(Decision::Reserved((credential, reservation, instructions, competency_modules, automatic, shared_file_proposal, session_slot)))
            }))?)
            .await;
            match result {
                Ok(Decision::MemoryWaiting) => {
                    let assignment = assignment
                        .as_deref()
                        .expect("only workers wait before booking");
                    let authorize = || async {
                        if let Some(error) = managed
                            .as_ref()
                            .and_then(|(_, watches)| watches.interruption())
                            .or_else(|| wait.as_ref().and_then(WorkerLaunch::interruption))
                        {
                            return Err(error);
                        }
                        let (task, owner, assignment) =
                            (task.clone(), owner.clone(), assignment.to_owned());
                        receive(self.executor.read_store(move |store| {
                            store.check_worker_launch(&task, &owner, &assignment)
                        })?)
                        .await
                    };
                    if let Err(error) = crate::native_resources::wait_for_worker_memory(
                        &self.executor,
                        &task,
                        assignment,
                        owner.epoch,
                        authorize,
                        memory_pressure,
                    )
                    .await
                    {
                        break Err(error);
                    }
                }
                Ok(Decision::RecheckRoute) => continue,
                Ok(Decision::Waiting(None)) if reason.is_some() => {
                    provider_wait = wait_id;
                    let (_, interrupts) = managed.as_mut().expect("provider hold is managed");
                    // Wake at expiry, on probe settlement, or on interruption. The
                    // same bounded recheck as local capacity catches durable-only changes.
                    let recheck = tokio::time::Instant::now() + Duration::from_secs(1);
                    tokio::select! {
                        _ = &mut route_wake => {},
                        _ = &mut changed => {},
                        _ = interrupts.changed() => {},
                        _ = tokio::time::sleep_until(until.map_or(recheck, |at| at.min(recheck))) => {},
                    }
                }
                Ok(Decision::Waiting(provider_slot)) => {
                    queued = true;
                    let interrupts = managed
                        .as_mut()
                        .map(|(_, watches)| watches)
                        .or_else(|| wait.as_mut().map(|w| &mut w.interrupts));
                    let parked = std::time::Instant::now();
                    tokio::select! {
                        _ = &mut slot_wake, if provider_slot.is_some() => {},
                        _ = &mut changed => {},
                        _ = &mut route_wake => {},
                        _ = async {
                            match interrupts {
                                Some(watches) => watches.changed().await,
                                None => std::future::pending().await,
                            }
                        } => {},
                        // Reconcile release and authority from other store writers too.
                        _ = tokio::time::sleep(Duration::from_secs(1)) => {},
                    }
                    slot_wait += parked.elapsed();
                }
                Ok(Decision::Reserved(admitted)) => break Ok(admitted),
                Err(error) => break Err(error),
            }
        };
        if let Some(wait) = &mut wait {
            // The transaction committed before the next contender can reserve.
            drop(wait.ticket.take());
        }
        if let (Some(assignment), true) = (assignment.as_ref(), queued) {
            crate::native_timing::record(
                &self.executor,
                &task,
                Scope::Assignment(assignment.clone()),
                Category::CapacityWait,
                crate::native_timing::outcome(&admitted),
                slot_wait,
            )
            .await;
        }
        if let (Err(error), true, Some(assignment)) = (&admitted, queued, assignment.clone()) {
            let (task, outcome) = (task.clone(), error.code().to_owned());
            let closed = async {
                receive(self.executor.write(move |db| {
                    if capacity_wait_open(db, &task, &assignment)? {
                        lifecycle::event_tx(
                            db,
                            &task,
                            "NATIVE_WORKER_CAPACITY_WAIT_ENDED",
                            json!({
                                "assignment_ref":assignment,"outcome":outcome
                            }),
                        )?;
                    }
                    Ok(())
                })?)
                .await
            }
            .await;
            // The interruption that ended the wait stays the reported cause; an
            // unrecorded end is only observational (the projection also requires a
            // live claim of the active stage of an unstopped task).
            if let Err(record) = closed {
                eprintln!(
                    "workspace-service: the end of an engine capacity wait was not recorded ({})",
                    record.code()
                );
            }
        }
        if let (Err(error), Some(id)) = (&admitted, provider_wait) {
            let (task, outcome) = (task.clone(), error.code());
            if let Err(record) = async {
                receive(self.executor.write(move |db| {
                    lifecycle::event_tx(
                        db,
                        &task,
                        "NATIVE_PROVIDER_ROUTE_WAIT_ENDED",
                        json!({
                            "wait_id":id, "outcome":outcome
                        }),
                    )?;
                    Ok(())
                })?)
                .await
            }
            .await
            {
                eprintln!(
                    "workspace-service: provider wait end was not recorded ({})",
                    record.code()
                );
            }
        }
        let (
            credential,
            reservation,
            instructions,
            competency_modules,
            automatic,
            shared_file_proposal,
            session_slot,
        ) = admitted?;
        // A coordinator or handoff start budget runs from here: the connection-slot and
        // provider-hold waits above are not the engine start.
        if let Some((_, watches)) = &mut managed {
            if watches.technical_start.is_none() {
                watches.technical_start = watches
                    .start_budget
                    .map(|budget| tokio::time::Instant::now() + budget);
            }
        }
        if let Some(error) = managed
            .as_ref()
            .and_then(|(_, watches)| watches.interruption())
            .or_else(|| wait.as_ref().and_then(WorkerLaunch::interruption))
        {
            self.settle_unstarted(credential, reservation).await?;
            return Err(error);
        }
        if let Some(id) = &worktree {
            let current = self
                .execution_checkout_for(&task, &owner, assignment.as_deref())
                .await
                .and_then(|current| {
                    if current.path() != root
                        || current.worktree.as_ref().map(|w| &w.id) != Some(id)
                    {
                        Err(CoreError::Refused("worktree_binding_invalid"))
                    } else {
                        Ok(())
                    }
                });
            if let Err(error) = current {
                self.settle_unstarted(credential, reservation).await?;
                return Err(error);
            }
        }
        let policy = Arc::new(CorePolicy {
            assignment_files: Default::default(),
            shared_file_proposal,
            mcp: self.mcp.clone(),
            worker_question: tokio::sync::Mutex::new(()),
            workspace_state: self.workspace_state.clone(),
            commands: self.commands.clone(),
            worker_stops: self.worker_stops.clone(),
            routes: self.routes.read().unwrap().clone(),
            permissions: self.permissions.read().unwrap().clone(),
            executor: self.executor.clone(),
            credential: credential.clone(),
            root: root.clone(),
            project_skills: std::sync::OnceLock::new(),
            logical: self.root.clone(),
            worktree: worktree.clone(),
            owner: owner.clone(),
            protected_roots: {
                let mut roots = vec![route.launch.credential_directory.clone()];
                if worktree.is_none() {
                    roots.push(
                        route
                            .launch
                            .executable
                            .parent()
                            .unwrap_or(&route.launch.executable)
                            .to_path_buf(),
                    );
                }
                roots
            },
            engine: engine_kind,
            ordinary_coordinator: matches!(who, SessionRole::Coordinator),
            shown_phase: Default::default(),
            display_session: Default::default(),
            mcp_servers: std::sync::Mutex::new(Vec::new()),
            activity: Default::default(),
            owner_requests: Default::default(),
            turn_guard: crate::native_turn_guard::TurnGuard::new(
                crate::native_turn_guard::TurnLimits::default(),
                assignment.is_some(),
            ),
            round_trips: Default::default(),
            guidance_changed: self.guidance_changed.clone(),
            dependency_changed: self.dependency_changed.clone(),
            #[cfg(feature = "test-observations")]
            project_read_observer: self.project_read_observer.read().unwrap().clone(),
            #[cfg(test)]
            guidance_read_busy: self.guidance_read_busy.clone(),
            #[cfg(test)]
            guidance_read_idle: self.guidance_read_idle.clone(),
        });
        let credentials = || {
            Credentials::new(
                credential.channel_id.clone(),
                self.root.clone(),
                credential.secret().into(),
            )
        };
        credentials().map_err(|_| CoreError::Refused("invalid_channel"))?;
        // Authorized from the same registry snapshot the attachment re-reads at this
        // start, so a server the owner installed after the host opened is not
        // refused by the host's start-up copy.
        let external_core = |registry: &crate::native_mcp::Registry| -> Arc<dyn cortex_engine::external::ExternalCore> {
            Arc::new(crate::native_mcp::CorePort {
                executor: self.executor.clone(),
                credential: credential.clone(),
                root: self.root.clone(),
                registry: registry.clone(),
                engine: engine_kind,
            })
        };
        let c = credential.clone();
        let authority = receive(self.executor.read(move |db| {
            let i = channels::authenticate(db, &c.channel_id, c.secret(), false)?;
            let scopes = if let Some(a) = &i.assignment {
                let raw: String = db.query_row(
                    "SELECT scope_json FROM runtime_nodes WHERE task_id=? AND assignment_ref=?",
                    (&i.task, a),
                    |r| r.get(0),
                )?;
                serde_json::from_str::<Vec<PathBuf>>(&raw)?
            } else {
                vec![]
            };
            let early_writer = crate::native_early_checks::writer_assignment(&i)
                .map(|assignment| crate::native_early_checks::Writer::new(assignment, c));
            Ok((view(&i), scopes, i.read_only, early_writer))
        })?)
        .await;
        let (identity, scopes, declared_read_only, early_writer) = match authority {
            Ok(authority) => authority,
            Err(error) => {
                self.settle_unstarted(credential, reservation).await?;
                if let Some(interrupted) = wait.as_ref().and_then(WorkerLaunch::interruption) {
                    return Err(interrupted);
                }
                return Err(error);
            }
        };
        if crate::native_skills::project_files(
            &identity.role,
            identity.profile.as_deref(),
            identity.stage.as_deref(),
        ) {
            let checkout = root.clone();
            let channel = credential.channel_id.clone();
            let catalogue = tokio::task::spawn_blocking(move || {
                crate::native_skills::StartupCatalogue::capture(&checkout, &channel)
            })
            .await
            .unwrap_or_else(|_| crate::native_skills::StartupCatalogue::unavailable());
            let _ = policy.project_skills.set(Arc::new(catalogue));
        }
        if let Some(error) = wait.as_ref().and_then(WorkerLaunch::interruption) {
            self.settle_unstarted(credential, reservation).await?;
            return Err(error);
        }
        // The owner-facing stop names the role whose session could not start.
        let blocker = if identity.role == "coordinator" {
            "coordinator_session_start_failed"
        } else {
            "native_session_start_failed"
        };
        // Later parts go before a closing output rule, which stays the last text.
        let mut instructions = instructions;
        crate::native_instructions::append(
            &mut instructions,
            &format!("\n\n{}", route.instructions),
        );
        if worktree.is_some() {
            crate::native_instructions::append(&mut instructions, "\n\nThis task uses a linked checkout. Use advertised Cortex project file tools for assigned repository edits.");
        }
        // OpenCode 2.4.5 trims its file substitution. Record the exact bytes
        // it will receive, including the complete role/profile body.
        let instructions = if engine_kind == EngineKind::OpenCode {
            instructions.trim().to_owned()
        } else {
            instructions
        };
        let mut attempt: u32 = 0;
        let mut continuation = coordinator_resume::Continuation::default();
        // Set once the session this attempt runs in was loaded from an earlier one.
        let mut resumed: Option<(cortex_core::session_resume::Kind, String)>;
        // The continued session's context as the resume gate sized it.
        let mut resumed_context: Option<ObservedContext>;
        let instructions_sha256 = {
            use sha2::{Digest, Sha256};
            format!("{:x}", Sha256::digest(instructions.as_bytes()))
        };
        // The node's competency modules are plan data that differs between nodes; a
        // continued session compares the rest and receives the new modules in its brief.
        let stable_instructions_sha256 = {
            use sha2::{Digest, Sha256};
            let stable = crate::native_instructions::without_competencies(
                &instructions,
                &competency_modules,
            );
            format!("{:x}", Sha256::digest(stable.as_bytes()))
        };
        // The competency sections a continued session receives in its brief when the
        // saved session was configured with other modules.
        let mut resumed_competencies: Option<Vec<String>>;
        let mut launch_wait_began = tokio::time::Instant::now();
        let mut launch_backoff = Duration::from_secs(1);
        // A scope refused because the unit is masked for a package upgrade: when the
        // refusals began and when the next start may try again (`wait_out_service_hold`).
        let mut masked_since: Option<tokio::time::Instant> = None;
        let mut masked_retry_at: Option<tokio::time::Instant> = None;
        let mut masked_backoff = Duration::from_secs(1);
        let mut hold_notice: Option<HoldNotice> = None;
        let (session, engine, broker, external, withheld) = loop {
            let waited = match wait_out_service_hold(
                &self.executor,
                &task,
                assignment.as_deref(),
                owner.epoch,
                [
                    managed.as_ref().map(|(_, watches)| watches),
                    wait.as_ref().map(|w| &w.interrupts),
                ],
                masked_retry_at.take(),
                &mut hold_notice,
            )
            .await
            {
                Ok(waited) => waited,
                Err(error) => {
                    self.settle_unstarted(credential, reservation).await?;
                    return Err(error);
                }
            };
            // Maintenance is not the start's time: its deadline moves by the wait.
            if let Some(at) = managed
                .as_mut()
                .and_then(|(_, watches)| watches.technical_start.as_mut())
            {
                *at += waited;
            }
            let authorize = |memory_wait: Duration| {
                let watches = managed.as_ref().map(|(_, watches)| watches);
                let worker = wait.as_ref();
                let authority = crate::native_resources::launch_authority(
                    &self.executor,
                    &task,
                    &owner,
                    &credential,
                );
                async move {
                    if let Some(error) = watches
                        .and_then(|watches| watches.interruption_after(memory_wait))
                        .or_else(|| worker.and_then(WorkerLaunch::interruption))
                    {
                        return Err(error);
                    }
                    authority.await
                }
            };
            let admit_host = || {
                crate::native_resources::admit_engine(
                    &self.executor,
                    &task,
                    assignment.as_deref(),
                    owner.epoch,
                    decision.as_deref(),
                    &authorize,
                )
            };
            #[cfg(not(test))]
            let admission = admit_host().await;
            #[cfg(test)]
            let admission = async {
                if let Some(slot) = &self.fixture_engine_startup {
                    authorize(Duration::ZERO).await?;
                    let acquisition = slot.acquire();
                    let permit = match managed.as_ref().and_then(|(_, watches)| {
                        watches
                            .technical_start
                            .map(|deadline| (deadline, watches.start_timeout))
                    }) {
                        Some((deadline, code)) => tokio::time::timeout_at(deadline, acquisition)
                            .await
                            .map_err(|_| CoreError::Refused(code))?,
                        None => acquisition.await,
                    }
                    .map_err(|_| CoreError::Refused("fixture_engine_startup_closed"))?;
                    authorize(Duration::ZERO).await?;
                    Ok(((None, Some(permit)), Duration::ZERO))
                } else {
                    admit_host()
                        .await
                        .map(|(permit, waited)| ((Some(permit), None), waited))
                }
            }
            .await;
            let (_startup, memory_wait) = match admission {
                Ok(permit) => permit,
                Err(error) => {
                    self.settle_unstarted(credential, reservation).await?;
                    return Err(error);
                }
            };
            launch_wait_began += memory_wait;
            if let Some(deadline) = managed
                .as_mut()
                .and_then(|(_, w)| w.technical_start.as_mut())
            {
                *deadline += memory_wait;
            }
            attempt += 1;
            resumed = None;
            resumed_context = None;
            resumed_competencies = None;
            let mut broker = None;
            let mut external = Vec::new();
            let mut withheld = Vec::new();
            let mut withheld_recorded = false;
            let mut engine: Option<Engine> = None;
            let mut phase = "broker";
            // The session is bound to its channel only after it is configured: until
            // then no MCP call can run (tools need a bound session), so a start that
            // fails before binding has had no effect and may start once more.
            let mut bound = false;
            let launch_started = std::time::Instant::now();
            let start = async {
                let broker_credentials = credentials().map_err(|_| Error::InvalidField {
                    field: "broker_credentials".into(),
                    reason: "generation_failed",
                })?;
                let gateway = Gateway::new(policy.clone(), broker_credentials);
                broker = Some(Broker::new(&route.broker_parent, Arc::new(gateway))?);
                phase = "external_mcp";
                // Linked and read-only routes may only get the packaged
                // isolated browser, never owner-configured processes.
                if !shared_file_proposal && !steering && !deciding {
                    let restricted = worktree.is_some() || declared_read_only;
                    self.mcp
                        .attach(
                            &identity,
                            restricted,
                            engine_kind,
                            &root,
                            &scopes,
                            &route.broker_parent,
                            &route.relay,
                            credentials,
                            &external_core,
                            || {
                                crate::native_access::observe_before_outside_effect(
                                    &self.executor,
                                    &credential,
                                    &self.root,
                                    false,
                                )
                            },
                            &mut external,
                            &mut withheld,
                        )
                        .await?;
                }
                phase = "launch";
                let mut launch = route.launch.clone();
                // Through Cortex's native Codex launcher the relays are App Server config
                // layers, not ACP servers: an ACP server list would replace the layer that
                // turns the owner's own Codex MCP servers off (see `CodexLauncher`).
                let by_launcher = match launch.codex_launcher.take() {
                    Some(launcher) => {
                        let mut relays =
                            vec![broker.as_ref().unwrap().entry("cortex", &route.relay)?];
                        relays.extend(external.iter().map(|a| a.entry()));
                        launch.codex_launcher = Some(launcher.with_mcp_servers(relays));
                        true
                    }
                    None => false,
                };
                // OpenCode's permission configuration allows the attached external MCP
                // servers like the `cortex` gateway (each call is re-checked by its
                // relay). A consultant works from its packet and gets none.
                if engine_kind == EngineKind::OpenCode
                    && !matches!(
                        identity.profile.as_deref(),
                        Some("senior-consultant" | "worker-senior-consultant")
                    )
                {
                    let names: Vec<String> = external.iter().filter_map(|a| a.name()).collect();
                    launch.base_environment.insert(
                        cortex_engine::environment::OPENCODE_MCP_SERVERS.into(),
                        serde_json::to_string(&names).unwrap_or_default(),
                    );
                }
                // A confined engine reaches its relays' brokers only through these
                // directories, shown read-only in its view; nothing else of the store.
                launch.expose(
                    std::iter::once(broker.as_ref().unwrap().directory().to_path_buf())
                        .chain(external.iter().filter_map(|a| a.broker_directory())),
                );
                let instruction_file =
                    matches!(engine_kind, EngineKind::Codex | EngineKind::OpenCode)
                        .then(|| {
                            broker
                                .as_ref()
                                .unwrap()
                                .write_model_instructions(&instructions)
                        })
                        .transpose()?;
                engine = Some(
                    Engine::launch_with_model_config(
                        launch,
                        policy.clone(),
                        instruction_file.as_deref(),
                        (engine_kind == EngineKind::Codex).then_some(route.model.as_str()),
                    )
                    .await?,
                );
                let e = engine.as_ref().unwrap();
                let b = broker.as_ref().unwrap();
                phase = "broker_bind";
                b.bind_engine(e.pid())?;
                for a in &external {
                    a.bind(e.pid())?;
                }
                phase = "initialize";
                e.initialize(route.deadline).await?;
                if visual.is_some() && !e.prompt_capabilities().image {
                    return Err(Error::Refused(
                        crate::native_visual_evidence::ENGINE_UNAVAILABLE,
                    ));
                }
                // An optional server that already exited (for example, one refused by
                // its own startup checks inside the containment) is withheld rather
                // than handed to the engine as a dead relay.
                phase = "external_mcp";
                let mut index = 0;
                while index < external.len() {
                    if external[index].exited() {
                        let a = external.remove(index);
                        let server = a.name().unwrap_or_default();
                        let detail = a.stderr_line();
                        crate::native_mcp_signin::request(&server);
                        a.shutdown().await?;
                        withheld.push(crate::native_mcp::Withheld {
                            server,
                            reason: "server_exited_before_session",
                            detail,
                        });
                    } else {
                        index += 1;
                    }
                }
                for a in external.iter().filter(|a| a.needs_sign_in()) {
                    if let Some(name) = a.name() {
                        crate::native_mcp_signin::request(&name);
                    }
                }
                *policy.mcp_servers.lock().unwrap() =
                    external.iter().filter_map(|a| a.name()).collect();
                phase = "session_new";
                let reviewer = identity.stage.as_deref() == Some("review")
                    && identity.profile.as_deref() == Some("worker-code-reviewer");
                let resumable = assignment.is_some()
                    && identity.role == "worker"
                    && (identity.stage.as_deref() == Some("execution") || reviewer);
                let servers = if by_launcher {
                    vec![]
                } else {
                    let mut servers = vec![b.entry("cortex", &route.relay)?];
                    servers.extend(external.iter().map(|a| a.entry()));
                    servers
                };
                // Every Claude session starts without native shell/edit/subagent
                // tools, bypass, hooks, plugins, skills or other MCP configuration.
                let meta =
                    (engine_kind == cortex_engine::environment::EngineKind::Claude).then(|| {
                        let mut meta = crate::native_engine_policy::claude_task_session_meta();
                        meta["systemPrompt"] = json!(&instructions);
                        if worktree.is_some() {
                            // Worktree code is not an authority for native settings.
                            meta["claudeCode"]["options"]["settingSources"] = json!([]);
                        }
                        meta
                    });
                // An execution attempt or interrupted review may continue an earlier engine session
                // (`session/load` on this new process) instead of starting one. Every
                // condition is observed: the engine's own `loadSession` advertisement,
                // the recorded route, checkout, role and instructions of the saved
                // session, and a claim that only one attempt can hold. The saved
                // history is replayed to a reader that only counts it, and this
                // attempt's channel and relays are new, so nothing replayed can act.
                let mut loaded = None;
                let mut review_access = None;
                let mut path_reason: &'static str = "not_applicable";
                // A related earlier session this fresh session's first capsule hands off
                // from (compact handoff), when one exists but cannot be continued.
                let mut handoff_from: Option<String> = None;
                if resumable {
                    let assignment = assignment.clone().unwrap_or_default();
                    if attempt > 1 {
                        path_reason = "startup_retry";
                    } else if !e.supports_load_session() {
                        path_reason = "load_unsupported";
                    } else {
                        let (t, a) = (identity.task.clone(), assignment.clone());
                        let lookup = receive(
                            self.executor
                                .read(move |db| cortex_core::session_resume::find_tx(db, &t, &a))
                                .map_err(engine_error)?,
                        )
                        .await
                        .map_err(engine_error)?;
                        path_reason = lookup.skipped.unwrap_or("no_candidate");
                        handoff_from = lookup
                            .oversized
                            .as_ref()
                            .map(|c| c.holder_assignment.clone());
                        let parameters = json!(route
                            .parameters
                            .iter()
                            .filter(|(k, _)| k.as_str() != "mode")
                            .collect::<std::collections::BTreeMap<_, _>>());
                        // Why `c` cannot be continued by this attempt, or `None`.
                        let mismatch =
                            |c: &cortex_core::session_resume::Candidate| -> Option<&'static str> {
                                if c.engine != engine_kind.name()
                                    || c.model != route.model
                                    || c.parameters != parameters
                                {
                                    Some("route_changed")
                                } else if c.cwd.as_deref() != root.to_str()
                                    || c.worktree != worktree
                                {
                                    Some("checkout_changed")
                                } else if c.profile != identity.profile
                                    || c.read_only != Some(declared_read_only)
                                {
                                    Some("role_changed")
                                } else if reviewer
                                    && (c.kind
                                        != cortex_core::session_resume::Kind::InterruptedReview
                                        || c.instructions_sha256.as_deref()
                                            != Some(instructions_sha256.as_str()))
                                {
                                    Some("review_instructions_changed")
                                } else if match c.stable_instructions_sha256.as_deref() {
                                    Some(stable) => stable != stable_instructions_sha256,
                                    None => {
                                        c.instructions_sha256.as_deref()
                                            != Some(instructions_sha256.as_str())
                                    }
                                } {
                                    Some("instructions_changed")
                                } else {
                                    None
                                }
                            };
                        // The newest candidate this attempt can continue; without one, the
                        // newest candidate's mismatch is the recorded reason.
                        let chosen = lookup.candidates.iter().find(|c| mismatch(c).is_none());
                        if let Some(newest) = lookup.candidates.first() {
                            handoff_from = Some(newest.holder_assignment.clone());
                            if chosen.is_none() {
                                path_reason = mismatch(newest).unwrap_or("claim_refused");
                            }
                        }
                        if let Some(c) = chosen.cloned() {
                            let (t, a, claim) =
                                (identity.task.clone(), assignment.clone(), c.clone());
                            let channel = credential.clone();
                            let (claimed, access_at_claim) = receive(
                                self.executor
                                    .write(move |db| {
                                        let access = if reviewer {
                                            let i = channels::authenticate(
                                                db,
                                                &channel.channel_id,
                                                channel.secret(),
                                                false,
                                            )?;
                                            if i.task != t
                                                || i.assignment.as_deref() != Some(a.as_str())
                                                || i.stage.as_deref() != Some("review")
                                                || i.session.is_some()
                                            {
                                                return Ok((false, None));
                                            }
                                            Some(cortex_core::access::current(db, &t)?)
                                        } else {
                                            None
                                        };
                                        Ok((
                                            cortex_core::session_resume::claim_tx(
                                                db, &t, &a, &claim,
                                            )?,
                                            access,
                                        ))
                                    })
                                    .map_err(engine_error)?,
                            )
                            .await
                            .map_err(engine_error)?;
                            if claimed {
                                phase = "session_load";
                                match e
                                    .load_session_with_meta(
                                        &c.session,
                                        &root,
                                        servers.clone(),
                                        meta.clone(),
                                        route.deadline,
                                    )
                                    .await
                                {
                                    Ok(done) => {
                                        path_reason = "resumed";
                                        review_access = access_at_claim;
                                        resumed = Some((c.kind, c.holder_assignment.clone()));
                                        resumed_context =
                                            c.context_tokens.map(|tokens| ObservedContext {
                                                tokens,
                                                window: None,
                                                basis: c.context_basis.unwrap_or("estimated"),
                                            });
                                        // Same stable instructions, other competency modules:
                                        // the brief carries this node's modules.
                                        if c.instructions_sha256.as_deref()
                                            != Some(instructions_sha256.as_str())
                                        {
                                            resumed_competencies = Some(
                                                crate::native_instructions::competency_sections(
                                                    &competency_modules,
                                                ),
                                            );
                                        }
                                        handoff_from = None;
                                        loaded = Some((done, c));
                                    }
                                    // The engine answered with a refusal: nothing was
                                    // loaded and the process is untouched.
                                    Err(
                                        Error::Rpc(_) | Error::Refused("load_session_not_found"),
                                    ) => {
                                        path_reason = "load_refused";
                                        handoff_from = Some(c.holder_assignment.clone());
                                    }
                                    Err(other) => return Err(other),
                                }
                                phase = "session_new";
                            } else {
                                path_reason = "session_already_continued";
                            }
                        }
                    }
                }
                // A fresh reviewer always receives the entire review packet.
                if reviewer {
                    handoff_from = None;
                }
                let coordinator_session = if main_coordinator {
                    phase = "session_load";
                    let loaded = Box::pin(continuation.load(
                        e,
                        &policy,
                        &route,
                        &instructions_sha256,
                        &servers,
                        &meta,
                    ))
                    .await?;
                    phase = "session_new";
                    loaded
                } else {
                    None
                };
                let (s, replay, path_candidate) = match (loaded, coordinator_session) {
                    (Some(((s, replay), candidate)), _) => (s, replay, Some(candidate)),
                    (None, Some(s)) => (s, cortex_engine::engine::Replay::default(), None),
                    (None, None) => (
                        e.start_session_with_meta(&root, servers, meta, route.deadline)
                            .await?,
                        cortex_engine::engine::Replay::default(),
                        None,
                    ),
                };
                // OpenCode fixes its Code Mode catalogue at the first prompt.
                // Do not race that snapshot: session/new succeeding does not
                // mean tools/list has completed.  A reconnect is handled by
                // Broker::wait_tools_ready, which accepts a later complete
                // generation within the bounded startup window.
                if engine_kind == EngineKind::OpenCode {
                    let settle = route.deadline.min(Duration::from_secs(2));
                    b.wait_tools_ready(settle)
                        .await
                        .map_err(|_| cortex_engine::Error::Refused("opencode_mcp_not_ready"))?;
                }
                phase = if continuation.resumed() {
                    "configure_model"
                } else {
                    "configure"
                };
                e.configure(&s, "model", &route.model, route.deadline)
                    .await?;
                phase = "configure";
                for (key, value) in &route.parameters {
                    if key != "mode" {
                        e.configure(&s, key, value, route.deadline).await?;
                    }
                }
                phase = "access_mode";
                let c = credential.clone();
                let (access, read_only) = receive(
                    self.executor
                        .read(move |db| {
                            let i = channels::authenticate(db, &c.channel_id, c.secret(), false)?;
                            Ok((
                                cortex_core::access::current(db, &i.task)?,
                                crate::native_engine_policy::read_only(&i),
                            ))
                        })
                        .map_err(engine_error)?,
                )
                .await
                .map_err(engine_error)?;
                // The engine mode depends on the channel's capability, never on the
                // access mode: no session runs in a mode that skips the engine's
                // permission requests. Codex follows the same routes as the other
                // engines (owner decision 2026-11-22).
                let mode = crate::native_engine_policy::native_mode(
                    engine_kind,
                    read_only || worktree.is_some() || shared_file_proposal,
                    &s.config_options(),
                )?;
                e.configure(&s, "mode", mode, route.deadline).await?;
                if engine_kind == cortex_engine::environment::EngineKind::Codex
                    && !crate::native_engine_policy::codex_native_confirmed(
                        &s.config_options(),
                        mode,
                    )
                {
                    return Err(Error::Refused("restricted_mode_unavailable"));
                }
                // Applying effort or the permission mode must not silently
                // restore the history's previous model.
                if engine_kind == EngineKind::Codex || continuation.needs_model_confirmation() {
                    phase = "configure_model";
                    continuation.confirm_model(&s.config_options(), &route.model)?;
                }
                phase = "bind_session";
                let c = credential.clone();
                let sid = s.id().to_owned();
                let claimed_access = continuation.access();
                bound = true;
                receive(
                    self.executor
                        .write(move |db| {
                            if let Some(expected) = review_access {
                                let i =
                                    channels::authenticate(db, &c.channel_id, c.secret(), false)?;
                                if cortex_core::access::current(db, &i.task)? != expected {
                                    return Err(CoreError::Refused("review_access_changed"));
                                }
                            }
                            if let Some(expected) = claimed_access {
                                let i =
                                    channels::authenticate(db, &c.channel_id, c.secret(), false)?;
                                if cortex_core::access::current(db, &i.task)? != expected {
                                    return Err(CoreError::Refused("coordinator_access_changed"));
                                }
                            }
                            channels::bind_session_tx(db, &c, &sid)
                        })
                        .map_err(engine_error)?,
                )
                .await
                .map_err(engine_error)?;
                let _ = policy.display_session.set(s.id().to_owned());
                crate::native_mcp::record_offered(&self.executor, &credential, &external)
                    .await
                    .map_err(engine_error)?;
                record_withheld(&self.executor, &credential, &withheld)
                    .await
                    .map_err(engine_error)?;
                withheld_recorded = true;
                // Display-only: the durable event above is the record, so a missing
                // display binding never stops the session.
                let _ = note_withheld(&self.executor, &credential, s.id(), engine_kind, &withheld)
                    .await;
                phase = "access_mode";
                let c = credential.clone();
                let selected = mode.to_owned();
                // The engine and model this session runs on, as the engine confirmed them in
                // `configure` (each reply must echo the exact value). The desktop shows a
                // worker's route from this record only, so shown and used cannot differ.
                let model_label = model_label(&s.config_options(), &route.model);
                let mut configured = json!({"channel_id":c.channel_id,"session":s.id(),
                    "engine":match engine_kind {
                        cortex_engine::environment::EngineKind::Codex => "codex-acp",
                        cortex_engine::environment::EngineKind::Claude => "claude-agent-acp",
                        cortex_engine::environment::EngineKind::OpenCode => "opencode",
                    },
                    "model":route.model,
                    "parameters":route.parameters.iter().filter(|(k,_)|k.as_str()!="mode").collect::<std::collections::BTreeMap<_,_>>()});
                // The engine's name for the model (an alias such as `default` reads with the
                // model it resolves to); absent when the engine names nothing better than the id.
                if let Some(label) = model_label {
                    configured["model_label"] = json!(label);
                }
                if let Some(binding) = policy.worktree_receipt() {
                    configured["checkout"] = binding;
                }
                // What a later attempt compares before it may continue this session.
                configured["assignment"] = json!(assignment);
                configured["cwd"] = json!(root.to_str());
                configured["worktree"] = json!(worktree);
                configured["profile"] = json!(identity.profile);
                if identity.stage.as_deref() == Some("review") {
                    configured["review_read_only"] = json!(read_only);
                    let tools = crate::native_instructions::catalogue(
                        &identity.role,
                        identity.profile.as_deref(),
                        Some("review"),
                    )
                    .ok();
                    configured["review_gateway_tools"] = json!(tools.as_ref().map(|tools| tools
                        .iter()
                        .filter_map(|tool| tool["name"].as_str())
                        .collect::<Vec<_>>()));
                }
                configured["read_only"] = json!(declared_read_only);
                configured["instructions_sha256"] = json!(instructions_sha256);
                configured["stable_instructions_sha256"] = json!(stable_instructions_sha256);
                configured["ordinary_coordinator"] = json!(policy.ordinary_coordinator);
                if technical.is_some() {
                    configured["main_coordinator_recovery"] = json!(true);
                }
                if worker_results.is_some() {
                    configured["main_coordinator_worker_results"] = json!(true);
                }
                if continuation.refresh_instructions() {
                    configured["coordinator_instructions_refresh"] = json!(true);
                }
                let coordinator_path =
                    main_coordinator.then(|| continuation.event(&c, &s, &route.model));
                let path_record = resumable.then(|| {
                    let mut path = json!({"assignment":assignment,"path":if path_candidate.is_some(){"resumed"}else{"fresh"},
                        "reason":path_reason,"kind":path_candidate.as_ref().map(|c|c.kind.as_str()),
                        "session":s.id(),"from_assignment":path_candidate.as_ref().map(|c|c.holder_assignment.clone()),
                        "load_supported":e.supports_load_session(),
                        "replayed_updates":replay.updates,"replayed_requests":replay.requests,"replay_executed":0});
                    // A fresh session related to an earlier one starts from a compact
                    // handoff instead of the full capsule (`recovery_context::delivery_tx`).
                    if let (None, Some(from)) = (&path_candidate, &handoff_from) {
                        path["seed"] = json!(cortex_core::session_resume::SEED_COMPACT_HANDOFF);
                        path["handoff_from"] = json!(from);
                    }
                    if resumed_competencies.is_some() {
                        path["competencies_changed"] = json!(true);
                    }
                    path
                });
                let s_id = s.id().to_owned();
                receive(self.executor.write(move |db| {
                    let i = channels::authenticate(db,&c.channel_id,c.secret(),false)?;
                    lifecycle::event_tx(db,&i.task,"NATIVE_ACCESS_MODE_CONFIRMED",
                        json!({"channel_id":c.channel_id,"mode":selected,"access":access,"session":i.session}))?;
                    configured["engine_session_ref"] = json!(format!("native:{}:{}", i.attempt, s_id));
                    lifecycle::event_tx(db,&i.task,"NATIVE_SESSION_CONFIGURED",configured)?;
                    if let Some(path) = coordinator_path {
                        let recovered = path["path"] == "fresh" && path["reason"] == "session_not_found";
                        let event = lifecycle::event_tx(db,&i.task,"COORDINATOR_SESSION_PATH",path)?;
                        if recovered {
                            cortex_core::workspace::record_coordinator_session_recovered_tx(
                                db, &i.task, event,
                            )?;
                        }
                    }
                    if let Some(path) = path_record {
                        lifecycle::event_tx(db,&i.task,cortex_core::session_resume::PATH,path)?;
                    }
                    Ok(())
                }).map_err(engine_error)?).await.map_err(engine_error)?;
                let c = credential.clone();
                receive(self.executor.write(move|db| {
                    let i=channels::authenticate(db,&c.channel_id,c.secret(),true)?;
                    let replaced:bool=db.query_row("SELECT count(*)>1 FROM delegation_provisioning WHERE task_id=? AND role_id='orchestrator' AND engine_session_ref IS NOT NULL",[&i.task],|r|r.get(0))?;
                    cortex_core::recovery_context::generation_tx(db,&c,if i.role=="coordinator" && replaced {"session_replacement"} else {"session_open"},None)?;
                    Ok(())
                }).map_err(engine_error)?).await.map_err(engine_error)?;
                Ok::<_, Error>(s)
            };
            let started = if let Some((deadline, code)) =
                managed.as_ref().and_then(|(_, watches)| {
                    watches
                        .technical_start
                        .map(|deadline| (deadline, watches.start_timeout))
                }) {
                match tokio::time::timeout_at(deadline, start).await {
                    Ok(result) => result,
                    Err(_) => Err(Error::Refused(code)),
                }
            } else {
                start.await
            };
            crate::native_timing::record(
                &self.executor,
                &identity.task,
                Scope::Channel(credential.channel_id.clone()),
                Category::EngineLaunch,
                crate::native_timing::outcome(&started),
                launch_started.elapsed(),
            )
            .await;
            let error = match started {
                Ok(s) => break (s, engine.unwrap(), broker.unwrap(), external, withheld),
                Err(error) => error,
            };
            // Only a completed owned wait releases capacity. Unknown effects
            // stay reserved/ambiguous; there is no automatic launch replay.
            // `Engine::launch` fails with `invalid_arguments` or
            // `authority_refused` only before it spawns (policy, launcher
            // preparation, launch environment); every post-spawn failure is
            // `io_error`. No process ever existed, so its absence is
            // trivially confirmed and recovery must not wait on it. A
            // `broker` failure happens before any process (engine or
            // external server) is started.
            let never_spawned = engine.is_none()
                && (phase == "broker"
                    || (phase == "launch"
                        && matches!(
                            error,
                            Error::Invalid | Error::InvalidField { .. } | Error::Forbidden
                        )));
            let diagnostics = engine.as_ref().map(Engine::diagnostics);
            let mut observation = if let Some(e) = engine.take() {
                if e.shutdown().await.is_ok() {
                    ProcessObservation::ConfirmedExited
                } else {
                    ProcessObservation::Unknown
                }
            } else if never_spawned {
                ProcessObservation::ConfirmedExited
            } else {
                ProcessObservation::Unknown
            };
            let broker_settled = if let Some(b) = broker.take() {
                b.shutdown().await.is_ok()
            } else {
                true
            };
            for a in external {
                if a.shutdown().await.is_err() {
                    observation = ProcessObservation::Unknown;
                }
            }
            // Per-server failures are withheld, not errors: an external_mcp
            // error now means a launched server's exit was not confirmed.
            if phase == "external_mcp" {
                observation = ProcessObservation::Unknown;
            }
            // Never authorize another load until the old process and every
            // relay are gone. A failure to persist the wait also stops retry.
            let waiting_for_load =
                if !bound && observation == ProcessObservation::ConfirmedExited && broker_settled {
                    match continuation.interrupted(&policy, phase, &error).await {
                        Ok(waiting) => waiting,
                        Err(error) => {
                            self.settle_unstarted(credential, reservation).await?;
                            return Err(error);
                        }
                    }
                } else {
                    false
                };
            // A scope the user manager refused while the package upgrade holds the unit
            // (or whose stderr names that refusal) is maintenance: nothing ran, nothing is
            // recorded as a failure, and the start waits for the hold to be lifted or for
            // the service stop instead of spending a retry, recovery or fallback attempt.
            if !bound && observation == ProcessObservation::ConfirmedExited && broker_settled {
                let refused = diagnostics
                    .as_ref()
                    .is_some_and(|d| crate::service_hold::refused_scope(&d.snapshot().stderr_tail));
                let held = crate::service_hold::held();
                let within = refused
                    && masked_since
                        .get_or_insert_with(tokio::time::Instant::now)
                        .elapsed()
                        < MASKED_SCOPE_RETRY_WINDOW;
                if held || within {
                    if !held {
                        masked_retry_at = Some(tokio::time::Instant::now() + masked_backoff);
                        masked_backoff = (masked_backoff * 2).min(Duration::from_secs(16));
                    }
                    attempt -= 1;
                    continue;
                }
            }
            // This attempt was not refused by the hold: its maintenance wait is over.
            hold_notice = None;
            // One bounded retry for an incompatible loaded history or a closed
            // transport before binding. Require confirmed exit. A fresh process,
            // broker and relays start under the same channel; both attempts are recorded.
            let retry = (!deciding || main_coordinator)
                && assignment.is_none()
                && !bound
                && observation == ProcessObservation::ConfirmedExited
                && broker_settled
                && !waiting_for_load
                && (continuation.switch_unsupported()
                    || (attempt == 1
                        && matches!(error, Error::Closed | Error::Io)
                        && matches!(phase, "configure" | "access_mode")));
            // The catalogue producer recognizes this same ACP authentication-required
            // response during session discovery. Unclassified transport failures keep
            // their generic startup diagnostic; no inference from engine text.
            let explicit_auth = automatic
                && !deciding
                && (phase == "session_new" || waiting_for_load)
                && matches!(error, Error::Rpc(-32000));
            let invalid_launch = matches!(phase, "broker" | "launch")
                && never_spawned
                && broker_settled
                && matches!(error, Error::Invalid | Error::InvalidField { .. });
            let blocker = if automatic && observation != ProcessObservation::ConfirmedExited {
                "native_session_outcome_unknown"
            } else if explicit_auth {
                "engine_authentication_required"
            } else if matches!(error, Error::Refused("technical_recovery_start_timeout"))
                && observation == ProcessObservation::ConfirmedExited
            {
                "technical_recovery_start_timeout"
            } else if invalid_launch && observation == ProcessObservation::ConfirmedExited {
                cortex_core::lifecycle::automatic::INVALID_SESSION_LAUNCH
            } else if matches!(
                error,
                Error::Refused(crate::native_visual_evidence::ENGINE_UNAVAILABLE)
            ) {
                crate::native_visual_evidence::ENGINE_UNAVAILABLE
            } else if worktree.is_some() && phase == "launch" && matches!(error, Error::Forbidden) {
                "worktree_confinement_unavailable"
            } else {
                blocker
            };
            let provider_limit = (managed.is_some()
                && observation == ProcessObservation::ConfirmedExited
                && broker_settled
                && !bound
                && (phase == "session_new" || waiting_for_load))
                .then(|| error.provider_limit())
                .flatten();
            // A managed worker start that failed for a generic reason (a handshake
            // deadline, a closed transport, an engine refusal) after its process, broker
            // and relays confirmably exited has no effect left to reconcile: the session
            // was never prompted. It ends only this assignment's attempt. The coordinator
            // receives the recorded cause, and sibling workers and their commands keep running.
            let isolated = managed.is_some()
                && assignment.is_some()
                && !deciding
                && !retry
                && blocker != crate::native_visual_evidence::ENGINE_UNAVAILABLE
                && provider_limit.is_none()
                && observation == ProcessObservation::ConfirmedExited
                && broker_settled;
            let failure = StartFailure {
                attempt,
                phase,
                // A refusal with a stable code (`restricted_mode_unavailable`, ...)
                // records that code; it is static and secret-free.
                error: match &error {
                    _ if provider_limit.is_some() => LIMITED.into(),
                    Error::Refused(code) => (*code).to_owned(),
                    other => other.to_string(),
                },
                role: identity.role.clone(),
                engine: engine_kind.name(),
                blocker: (!retry && provider_limit.is_none()).then_some(blocker),
                detail: match &error {
                    Error::InvalidField { field, reason } => {
                        Some(json!({"field":field,"reason":reason}))
                    }
                    Error::Invalid if invalid_launch => {
                        Some(json!({"reason":"invalid_launch_configuration"}))
                    }
                    _ => None,
                },
                diagnostics: diagnostics
                    .filter(|_| provider_limit.is_none())
                    .map(|d| d.snapshot()),
                withheld: if withheld_recorded {
                    vec![]
                } else {
                    withheld
                        .iter()
                        .map(|w| (w.server.clone(), w.reason))
                        .collect()
                },
                isolated,
            };
            // A temporary launch or load failure uses the same bounded backoff.
            // Authentication and provider holds have their own recovery paths.
            if (!deciding || main_coordinator)
                && assignment.is_none()
                && ((phase == "launch" && transient_launch_refusal(&error))
                    || (waiting_for_load
                        && error.provider_limit().is_none()
                        && !matches!(error, Error::Rpc(-32000))))
                && observation == ProcessObservation::ConfirmedExited
                && broker_settled
                && launch_wait_began.elapsed() < LAUNCH_RETRY_WINDOW
            {
                tokio::time::sleep(launch_backoff).await;
                launch_backoff = (launch_backoff * 2).min(Duration::from_secs(16));
                attempt -= 1;
                continue;
            }
            if retry {
                record_start_failure(&self.executor, &credential, failure).await?;
                continue;
            }
            if let (Some((attempt, _)), Some(limit)) = (&mut managed, provider_limit) {
                attempt.limited(limit, credential.channel_id.clone());
            }
            let recorded = record_start_failure(&self.executor, &credential, failure).await;
            // The same refusal would repeat on this connection: hold it out of route
            // selection now so the next start goes to a compatible route.
            if !deciding
                && phase == "access_mode"
                && !bound
                && matches!(error, Error::Refused("restricted_mode_unavailable"))
                && observation == ProcessObservation::ConfirmedExited
            {
                let _ = record_restricted_mode_hold(
                    &self.executor,
                    &credential,
                    &route.connection,
                    engine_kind.name(),
                    &route.model,
                    &identity.role,
                )
                .await;
            }
            let auth_before_work = engine_kind == cortex_engine::environment::EngineKind::Claude
                && (phase == "session_new" || waiting_for_load)
                && matches!(error, Error::Rpc(-32000))
                && managed.is_some()
                && broker_settled
                && !bound
                && observation == ProcessObservation::ConfirmedExited;
            let attempt_ending = if auth_before_work && assignment.is_some() {
                Some(AttemptEnding::Observed(
                    "engine_authentication_required_before_work",
                    "authorization_loss",
                    json!({"phase":"session_new","auth_replay_safe":true}),
                ))
            } else if isolated {
                let ending = json!({"cause":WORKER_START_FAILED,"phase":phase,
                    "error":match &error { Error::Refused(code) => (*code).to_owned(), other => other.to_string() },
                    "origin":"runtime","scope":"assignment"});
                Some(AttemptEnding::Observed(
                    WORKER_START_FAILED,
                    crate::native_runtime::worker_ending_class(WORKER_START_FAILED, &ending),
                    ending,
                ))
            } else {
                None
            };
            settle(
                &self.executor,
                credential.clone(),
                reservation,
                observation,
                provider_limit,
                attempt_ending,
            )
            .await?;
            if observation == ProcessObservation::ConfirmedExited {
                self.capacity_changed.notify_waiters();
            }
            recorded?;
            if auth_before_work {
                return Err(CoreError::Refused(
                    "engine_authentication_required_before_work",
                ));
            }
            if explicit_auth && observation == ProcessObservation::ConfirmedExited {
                let t = identity.task.clone();
                let connection = route.connection.clone();
                receive(self.executor.write(move |db| {
                    lifecycle::event_tx(
                        db,
                        &t,
                        "NATIVE_AUTOMATIC_AUTH_BLOCKED",
                        json!({"connection":connection,"engine":engine_kind.name()}),
                    )?;
                    Ok(())
                })?)
                .await?;
            }
            if provider_limit.is_some() {
                return Err(CoreError::Refused(LIMITED));
            }
            if isolated {
                return Err(CoreError::Refused(WORKER_START_FAILED));
            }
            return Err(CoreError::Refused(blocker));
        };
        Ok(SessionDriver {
            #[cfg(test)]
            wait_for_shutdown_monitor: false,
            technical_delivery_deadline: technical
                .as_ref()
                .and_then(|_| managed.as_ref()?.1.technical_start),
            early_writer,
            executor: self.executor.clone(),
            capacity_changed: self.capacity_changed.clone(),
            credential,
            reservation,
            engine,
            broker,
            external,
            withheld: withheld.into_iter().map(|w| (w.server, w.reason)).collect(),
            session,
            instructions,
            resumed_coordinator: continuation.resumed(),
            refresh_instructions: continuation.refresh_instructions(),
            competency_modules,
            engine_kind,
            policy,
            active_steering: steering,
            worker_results,
            visual,
            delivered_attachments: std::sync::Mutex::new(std::collections::HashSet::new()),
            refusal_is_degenerate: std::sync::atomic::AtomicBool::new(false),
            worker_refused: std::sync::atomic::AtomicBool::new(false),
            dispatched_prompts: std::sync::atomic::AtomicI64::new(0),
            occupancy: Arc::default(),
            observed_context: std::sync::Mutex::new(resumed_context),
            runtime_cancelled: std::sync::atomic::AtomicBool::new(false),
            provider_refusal: Default::default(),
            ledger: crate::native_routes::cost::Subject::new(
                &route.connection,
                engine_kind.name(),
                &route.model,
                route.parameters.get("thought_level").map(String::as_str),
            ),
            session_slot: Some((session_slot, slot_identity.0, slot_identity.1, slot_home)),
            resumed,
            resumed_competencies,
        })
    }

    async fn settle_unstarted(
        &self,
        credential: Credential,
        reservation: String,
    ) -> CoreResult<()> {
        settle(
            &self.executor,
            credential,
            reservation,
            ProcessObservation::ConfirmedExited,
            None,
            None,
        )
        .await?;
        self.capacity_changed.notify_waiters();
        Ok(())
    }
}

/// Whether this assignment's latest engine capacity wait has not ended yet.
fn capacity_wait_open(db: &rusqlite::Connection, task: &str, assignment: &str) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=?1
         AND e.type='NATIVE_WORKER_CAPACITY_WAITING' AND json_extract(e.payload_json,'$.assignment_ref')=?2
         AND NOT EXISTS(SELECT 1 FROM runtime_events x WHERE x.task_id=e.task_id AND x.id>e.id
            AND x.type='NATIVE_WORKER_CAPACITY_WAIT_ENDED' AND json_extract(x.payload_json,'$.assignment_ref')=?2))",
        (task, assignment),
        |row| row.get(0),
    )?)
}

/// A batch registers claims before polling any of their futures. Unresolved
/// predecessors can be on this connection; a known different route never holds it.
#[derive(Default)]
pub(super) struct WorkerLaunchOrder {
    queue: std::sync::Mutex<std::collections::VecDeque<(String, Option<LaunchSelection>)>>,
}

struct LaunchSelection {
    connection: String,
    route: Option<crate::native_route_hold::RouteKey>,
    held: bool,
}
impl WorkerLaunchOrder {
    pub(super) fn push(
        self: &Arc<Self>,
        assignment: String,
        changed: Arc<tokio::sync::Notify>,
    ) -> LaunchTicket {
        self.queue
            .lock()
            .unwrap()
            .push_back((assignment.clone(), None));
        LaunchTicket {
            order: self.clone(),
            assignment,
            changed,
        }
    }
}
pub(super) struct LaunchTicket {
    order: Arc<WorkerLaunchOrder>,
    assignment: String,
    changed: Arc<tokio::sync::Notify>,
}
impl LaunchTicket {
    fn select(&self, connection: &str, route: Option<&crate::native_route_hold::RouteKey>) {
        let mut queue = self.order.queue.lock().unwrap();
        let (_, selection) = queue
            .iter_mut()
            .find(|(a, _)| a == &self.assignment)
            .unwrap();
        *selection = Some(LaunchSelection {
            connection: connection.into(),
            route: route.cloned(),
            held: false,
        });
        self.changed.notify_waiters();
    }

    fn set_held(&self, held: bool) {
        let mut queue = self.order.queue.lock().unwrap();
        let (_, selection) = queue
            .iter_mut()
            .find(|(a, _)| a == &self.assignment)
            .unwrap();
        let selection = selection.as_mut().unwrap();
        if selection.held != held {
            selection.held = held;
            self.changed.notify_waiters();
        }
    }

    fn first_for_route(&self, route: &crate::native_route_hold::RouteKey) -> bool {
        for (assignment, selection) in self.order.queue.lock().unwrap().iter() {
            if assignment == &self.assignment {
                return true;
            }
            if selection
                .as_ref()
                .is_none_or(|s| s.route.as_ref() == Some(route))
            {
                return false;
            }
        }
        false
    }
    fn first_on(&self, connection: &str) -> bool {
        for (assignment, route) in self.order.queue.lock().unwrap().iter() {
            if assignment == &self.assignment {
                return true;
            }
            if route
                .as_ref()
                .is_none_or(|s| !s.held && s.connection == connection)
            {
                return false;
            }
        }
        false
    }
}
impl Drop for LaunchTicket {
    fn drop(&mut self) {
        self.order
            .queue
            .lock()
            .unwrap()
            .retain(|(a, _)| a != &self.assignment);
        self.changed.notify_waiters();
    }
}
/// Use the ACP wire-send acknowledgement to separate launch/preparation from the reply.
async fn technical_turn_after_delivery<T>(
    prompt: impl std::future::Future<Output = CoreResult<T>>,
    delivered: tokio::sync::oneshot::Receiver<tokio::time::Instant>,
    start_deadline: tokio::time::Instant,
    reply_budget: Duration,
) -> CoreResult<T> {
    tokio::pin!(prompt);
    let sent = tokio::select! {
        biased;
        sent = delivered => sent.map_err(|_| CoreError::Refused("technical_recovery_delivery_unconfirmed"))?,
        _ = tokio::time::sleep_until(start_deadline) => return Err(CoreError::Refused("technical_recovery_start_timeout")),
        result = &mut prompt => return result,
    };
    if sent >= start_deadline {
        return Err(CoreError::Refused("technical_recovery_start_timeout"));
    }
    tokio::select! {
        biased;
        _ = tokio::time::sleep_until(sent + reply_budget) => Err(CoreError::Refused("technical_recovery_turn_timeout")),
        result = &mut prompt => result,
    }
}

#[cfg(test)]
mod technical_deadline_tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn memory_wait_preserves_remaining_start_time_and_honors_stop() {
        let (stop, watch) = tokio::sync::watch::channel(false);
        let watches = LaunchInterrupts {
            service: watch.clone(),
            batch: watch.clone(),
            worker: watch,
            technical_start: Some(tokio::time::Instant::now() + Duration::from_secs(30)),
            start_budget: None,
            start_timeout: TURN_START_TIMEOUT,
        };
        let memory_wait = Duration::from_secs(180);
        tokio::time::advance(memory_wait + Duration::from_secs(29)).await;
        assert!(watches.interruption_after(memory_wait).is_none());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(
            watches.interruption_after(memory_wait).unwrap().code(),
            TURN_START_TIMEOUT
        );
        stop.send(true).unwrap();
        assert_eq!(
            watches.interruption_after(memory_wait).unwrap().code(),
            "native_service_stopped"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn technical_reply_uses_its_full_budget_after_startup_delay() {
        let start = tokio::time::Instant::now();
        let budget = Duration::from_secs(60);
        let reply = |active: u64| async move {
            let (sent, delivered) = tokio::sync::oneshot::channel();
            let prompt = async {
                tokio::time::sleep(Duration::from_secs(18)).await;
                sent.send(tokio::time::Instant::now()).unwrap();
                tokio::time::sleep(Duration::from_secs(active)).await;
                Ok::<_, CoreError>("keep_both")
            };
            technical_turn_after_delivery(
                prompt,
                delivered,
                tokio::time::Instant::now() + Duration::from_secs(30),
                budget,
            )
            .await
        };
        assert_eq!(reply(45).await.unwrap(), "keep_both");
        assert_eq!(start.elapsed(), Duration::from_secs(63));

        let reply_started = tokio::time::Instant::now();
        assert_eq!(
            reply(61).await.unwrap_err().code(),
            "technical_recovery_turn_timeout"
        );
        assert_eq!(reply_started.elapsed(), Duration::from_secs(78));

        let (_sent, delivered) = tokio::sync::oneshot::channel();
        let start = tokio::time::Instant::now();
        let result = technical_turn_after_delivery(
            std::future::pending::<CoreResult<()>>(),
            delivered,
            start + Duration::from_secs(30),
            budget,
        )
        .await;
        assert_eq!(
            result.unwrap_err().code(),
            "technical_recovery_start_timeout"
        );
        assert_eq!(start.elapsed(), Duration::from_secs(30));
    }
}

type StopWatch = tokio::sync::watch::Receiver<bool>;

#[derive(Clone)]
pub(super) struct LaunchInterrupts {
    pub service: StopWatch,
    pub batch: StopWatch,
    pub worker: StopWatch,
    /// The hard deadline of the session start, when the turn has one: a technical-recovery
    /// turn sets it from launch; a coordinator or handoff turn's is set from
    /// `start_budget` once the connection-slot and provider-hold waits are over.
    pub technical_start: Option<tokio::time::Instant>,
    /// The budget of a coordinator or handoff start (engine admission and handshake).
    pub start_budget: Option<Duration>,
    /// The refusal a start that passed `technical_start` ends with.
    pub start_timeout: &'static str,
}
/// A coordinator or handoff turn whose session did not start within its hard deadline.
pub(super) const TURN_START_TIMEOUT: &str = "turn_start_timeout";
impl LaunchInterrupts {
    fn interruption(&self) -> Option<CoreError> {
        self.interruption_after(Duration::ZERO)
    }

    fn interruption_after(&self, memory_wait: Duration) -> Option<CoreError> {
        self.stopped().or_else(|| {
            self.technical_start
                .is_some_and(|at| tokio::time::Instant::now() >= at + memory_wait)
                .then_some(CoreError::Refused(self.start_timeout))
        })
    }

    /// A stop of the service, the batch or the worker; the start deadline is not one.
    fn stopped(&self) -> Option<CoreError> {
        let code = if *self.service.borrow() || self.service.has_changed().is_err() {
            "native_service_stopped"
        } else if *self.batch.borrow() || self.batch.has_changed().is_err() {
            "native_task_interrupted"
        } else if *self.worker.borrow() || self.worker.has_changed().is_err() {
            "native_worker_stopped_before_launch"
        } else {
            return None;
        };
        Some(CoreError::Refused(code))
    }

    async fn changed(&mut self) {
        tokio::select! {
            _ = self.service.changed() => {},
            _ = self.batch.changed() => {},
            _ = self.worker.changed() => {},
        }
    }
}
pub(super) struct WorkerLaunch {
    ticket: Option<LaunchTicket>,
    interrupts: LaunchInterrupts,
}
impl WorkerLaunch {
    pub(super) fn new(
        ticket: LaunchTicket,
        service: StopWatch,
        batch: StopWatch,
        worker: StopWatch,
    ) -> Self {
        Self {
            ticket: Some(ticket),
            interrupts: LaunchInterrupts {
                service,
                batch,
                worker,
                technical_start: None,
                start_budget: None,
                start_timeout: "technical_recovery_start_timeout",
            },
        }
    }

    fn interruption(&self) -> Option<CoreError> {
        self.interrupts.interruption()
    }
}
/// A session's context occupancy as the runtime observed it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObservedContext {
    pub tokens: u64,
    /// The engine-reported context window, when it sent one.
    pub window: Option<u64>,
    /// `reported` (engine `usage_update`) or `estimated` (the resume gate's estimate).
    pub basis: &'static str,
}
#[derive(Clone)]
pub enum SessionRole {
    Coordinator,
    ActiveSteering,
    WorkerResults {
        revision: i64,
        after: i64,
        through: i64,
    },
    PeerCoordination {
        through: i64,
    },
    OwnerDecision {
        obstacle: String,
    },
    Handoff {
        node: String,
    },
    DependencyHandoff {
        wait: String,
        snapshot: String,
        repair: bool,
    },
    SharedConflict {
        conflict: String,
    },
    TechnicalRecovery {
        request: String,
        action: String,
    },
    Worker {
        assignment: String,
    },
}
#[derive(Clone)]
pub struct SessionRoute {
    pub launch: LaunchSpec,
    pub relay: PathBuf,
    pub broker_parent: PathBuf,
    pub connection: String,
    pub connection_limit: u16,
    pub model: String,
    pub parameters: std::collections::BTreeMap<String, String>,
    pub instructions: String,
    pub deadline: Duration,
}
#[derive(Debug)]
pub struct Turn {
    pub stop_reason: String,
    pub updates: usize,
    pub compacted: bool,
    pub(crate) steering_confirmed: bool,
}
#[derive(Debug)]
pub struct SettledWaitDelivery {
    /// There may be durable delivery evidence even when the ACP reply was lost.
    pub turn: Option<Turn>,
}

#[derive(Clone, Copy)]
pub(super) struct SteeringPrompt {
    pub after: i64,
    pub through: i64,
    pub deadline: tokio::time::Instant,
}
/// An open writing-worker turn: its identity, its start event and the checkout's
/// dirty paths before the prompt (`SessionDriver::open_writer_turn`).
struct WriterTurn {
    turn: String,
    since: i64,
    checkout: Option<Value>,
    before: crate::native_change_set::Snapshot,
}
/// How often an active worker prompt checks whether its authority was revoked.
const REVOCATION_POLL: Duration = Duration::from_secs(1);
/// How long the runtime waits for an engine it terminated after an unanswered cancel
/// to be observed gone (SIGTERM, then SIGKILL after 2 s, see `cortex_engine`).
const RUNTIME_TERMINATION_WAIT: Duration = Duration::from_secs(6);
/// How often a running turn is checked for silence.
const SILENCE_POLL: Duration = Duration::from_secs(15);
/// How long a revoked worker turn may keep running to end by itself (its closing
/// reply after its own accepted replan or escalation) before it is cancelled.
const REVOKED_FINISH_GRACE: Duration = cortex_engine::engine::TERMINAL_PROMPT_GRACE;
/// How long a revoked worker's engine has to answer `session/cancel` with its prompt
/// reply before the turn ends as outcome-unknown and the session is terminated. ACP
/// agents reply once they have aborted in-flight tool calls, normally within seconds;
/// the margin covers a slow abort while staying far below a model's own run time.
const REVOKED_CANCEL_GRACE: Duration = Duration::from_secs(25);
pub(crate) enum SessionWait {
    CoordinatorPlanHandedOff,
    QuestionWriterRetiring,
    Open(Option<Duration>),
    Command(tokio::sync::watch::Receiver<bool>),
    ExternalJob(Duration),
    /// An open external-job watch: the turn ends and the runtime parks the node.
    ExternalJobWatch,
    DependencyCheckpoint,
    DependencyPending(Value),
    Ready,
    None,
}

pub struct SessionDriver {
    pub(super) technical_delivery_deadline: Option<tokio::time::Instant>,
    #[cfg(test)]
    pub(crate) wait_for_shutdown_monitor: bool,
    pub(crate) early_writer: Option<crate::native_early_checks::Writer>,
    executor: Arc<StoreExecutor>,
    capacity_changed: Arc<tokio::sync::Notify>,
    credential: Credential,
    reservation: String,
    engine: Engine,
    broker: Broker,
    external: Vec<crate::native_mcp::Attachment>,
    withheld: Vec<(String, &'static str)>,
    session: Session,
    instructions: String,
    resumed_coordinator: bool,
    refresh_instructions: bool,
    competency_modules: Vec<Value>,
    engine_kind: cortex_engine::environment::EngineKind,
    policy: Arc<CorePolicy>,
    active_steering: bool,
    worker_results: Option<(i64, i64, i64)>,
    visual: Option<crate::native_visual_evidence::Evidence>,
    /// Retained attachment bodies already delivered to this engine session.
    delivered_attachments: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Whether an ACP `refusal` stop ends a turn as degenerate (set for runtime-driven
    /// turns; see [`SessionDriver::treat_refusal_as_degenerate`]).
    refusal_is_degenerate: std::sync::atomic::AtomicBool,
    worker_refused: std::sync::atomic::AtomicBool,
    dispatched_prompts: std::sync::atomic::AtomicI64,
    /// The latest `usage_update` (`used`, `size`) of the current prompt: the engine's own
    /// context occupancy, recorded with the turn's usage (`session_resume`).
    occupancy: Arc<std::sync::Mutex<Option<(u64, u64)>>>,
    /// The session's context as the runtime last observed it (the engine's newest
    /// `usage_update`, or the resume gate's size of a continued session). Unlike
    /// `occupancy` it is never cleared, so a later prompt can show it to the model.
    observed_context: std::sync::Mutex<Option<ObservedContext>>,
    /// The runtime itself asked the engine to cancel the current turn (a revoked
    /// worker, a tripped guard or the owner's guidance preemption), so an unanswered
    /// cancel is the runtime's own interruption, not an unexplained loss.
    runtime_cancelled: std::sync::atomic::AtomicBool,
    provider_refusal: std::sync::Mutex<Option<cortex_engine::ProviderLimit>>,
    /// The route this session runs on, for the observed-cost journal.
    ledger: Option<crate::native_routes::cost::Subject>,
    /// The owner-set provider/model session slot, held until the driver is dropped,
    /// and the engine and model its requests are rate-counted against.
    session_slot: Option<(
        crate::native_slots::SessionSlot,
        &'static str,
        String,
        std::path::PathBuf,
    )>,
    /// Set when this attempt continues an earlier engine session (`session/load`).
    resumed: Option<(cortex_core::session_resume::Kind, String)>,
    /// This node's competency sections, when the continued session was configured with
    /// other modules (its stable instructions matched).
    resumed_competencies: Option<Vec<String>>,
}

/// A dispatched prompt is banked once, even when an outer runtime select drops
/// the prompt future. Queue on drop, before any subsequent session shutdown
/// write, without awaiting the accounting transaction on the turn's path.
struct PromptUsage<'a> {
    executor: &'a StoreExecutor,
    runtime: tokio::runtime::Handle,
    task: String,
    attempt: String,
    session: String,
    call: std::sync::OnceLock<(String, i64)>,
    reason: Option<String>,
    tokens: Option<Value>,
    occupancy: Arc<std::sync::Mutex<Option<(u64, u64)>>>,
    failed: bool,
    ledger: Option<crate::native_routes::cost::Subject>,
}

impl PromptUsage<'_> {
    fn enqueue(&mut self) {
        let Some((id, sequence)) = self.call.take() else {
            return;
        };
        let (task, attempt, session) = (
            std::mem::take(&mut self.task),
            std::mem::take(&mut self.attempt),
            std::mem::take(&mut self.session),
        );
        let reason = self.reason.take();
        let occupancy = self
            .occupancy
            .lock()
            .ok()
            .and_then(|mut latest| latest.take());
        let (basis, tokens) = match self.tokens.take() {
            Some(tokens) => {
                // Best effort and machine-level: the observed-cost journal outlives
                // the task's own usage rows.
                if let Some(subject) = &self.ledger {
                    if let Some(total) = crate::notifier::progress::token_total(&tokens) {
                        subject.record(total);
                    }
                }
                ("engine_reported", tokens)
            }
            None => ("unknown", json!({})),
        };
        let mut tokens = tokens;
        if let Some((used, size)) = occupancy {
            cortex_core::session_resume::record_occupancy(&mut tokens, used, size);
        }
        let tokens = tokens.to_string();
        let failed = self.failed;
        match self.executor.write(move |db| {
            db.execute(
                "INSERT INTO usage_records(id,task_id,attempt_id,engine_session_ref,
                 call_sequence,basis,tokens_json,stop_reason,failed,created_at)
                 VALUES (?,?,?,?,?,?,?,?,?,?)",
                (
                    id,
                    task,
                    attempt,
                    session,
                    sequence,
                    basis,
                    tokens,
                    reason,
                    failed,
                    cortex_core::now(),
                ),
            )?;
            Ok(())
        }) {
            Ok(receipt) => {
                self.runtime.spawn(async move {
                    if let Err(error) = receive(receipt).await {
                        usage_write_diagnostic(&error);
                    }
                });
            }
            Err(error) => usage_write_diagnostic(&error),
        }
    }
}

impl Drop for PromptUsage<'_> {
    fn drop(&mut self) {
        self.enqueue();
    }
}

fn usage_write_diagnostic(error: &CoreError) {
    use std::io::Write as _;
    let _ = writeln!(
        std::io::stderr(),
        "workspace-service: prompt usage was not recorded ({})",
        error.code()
    );
}

impl SessionDriver {
    pub(super) fn memory_checkout(&self) -> &std::path::Path {
        &self.policy.root
    }
    pub fn session_id(&self) -> &str {
        self.session.id()
    }
    /// The note a continued session's brief carries, or `None` for a fresh session.
    /// The session's context as the runtime last observed it, if it observed any.
    pub(crate) fn observed_context(&self) -> Option<ObservedContext> {
        self.observed_context.lock().ok().and_then(|seen| *seen)
    }

    pub(crate) fn continuation_note(&self) -> Option<Value> {
        self.resumed.as_ref().map(|(kind, from)| {
            let mut note = json!({"kind":kind.as_str(),"continued_from_assignment":from,"note":kind.note(),
                "rules":"This attempt has a new channel. Use the current tools. All command references in replayed turns belong to previous channels.",
                "command_history":lifecycle::worker_checks::EARLIER_ATTEMPT_RECEIPT_RULE});
            if let Some(sections) = &self.resumed_competencies {
                note["competency_modules"] = json!({
                    "note":"This node's competency modules replace the ones of the earlier node in this session.",
                    "sections":sections.iter().map(|s| s.trim()).collect::<Vec<_>>()});
            }
            note
        })
    }
    fn provider_refusal(
        &self,
    ) -> Option<(
        cortex_engine::ProviderLimit,
        Arc<std::sync::atomic::AtomicBool>,
    )> {
        self.provider_refusal
            .lock()
            .unwrap()
            .map(|limit| (limit, self.policy.activity.clone()))
    }

    /// Deliver the assignment's required reports inline at dispatch, recorded as
    /// the worker's own `read_report` reads on this channel and attempt.
    pub async fn deliver_required_reports(&self) -> CoreResult<Option<Value>> {
        let c = self.credential.clone();
        receive(self.executor.publication(move |store| {
            let i = store.read(|db| channels::authenticate(db, &c.channel_id, c.secret(), true))?;
            Ok(crate::native_review_delivery::at_dispatch(store, &c, &i))
        })?)
        .await
    }

    /// Prepare the exact execution brief the trusted scheduler will deliver.
    pub async fn prepare_assignment_brief(
        &self,
        owner: &OwnerEpoch,
        mut brief: Value,
    ) -> CoreResult<String> {
        cortex_core::assignment_brief::bound(&mut brief);
        let c = self.credential.clone();
        let owner = owner.clone();
        let root = self.policy.root.clone();
        receive(self.executor.write(move |db| {
            let i = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
            cortex_core::ownership::check_tx(db, &i.task, &owner)?;
            if i.role != "worker"
                || i.stage.as_deref() != Some("execution")
                || brief["stage"] != "execution"
                || i.assignment.is_none()
                || i.assignment.as_deref() != brief["assignment_ref"].as_str()
            {
                return Err(CoreError::Refused(
                    "native_worker_brief_assignment_mismatch",
                ));
            }
            crate::native_command_credential::PublicationGuard::load(&root)?.check(&brief)?;
            let prompt = ordered_prompt(&brief);
            lifecycle::event_tx(
                db,
                &i.task,
                "NATIVE_WORKER_BRIEF_RETAINED",
                json!({"brief":brief}),
            )?;
            Ok(prompt)
        })?)
        .await
    }

    /// Drain ACP updates concurrently. Chat/end_turn never become tool authority.
    pub async fn prompt(&self, text: &str) -> CoreResult<Turn> {
        self.prompt_guidance(text, &[]).await
    }

    pub(super) async fn prompt_continuation(&self, text: &str, suffix: &str) -> CoreResult<Turn> {
        self.prompt_inner(text, &[], None, None, Some(suffix)).await
    }

    pub(crate) async fn prompt_guidance(&self, text: &str, guidance: &[Value]) -> CoreResult<Turn> {
        let mut result = self.prompt_inner(text, guidance, None, None, None).await;
        while result
            .as_ref()
            .is_err_and(|error| error.code() == crate::native_turn_guard::REVIEW_BUDGET)
        {
            result = self.prompt_inner(
                "The previous turn reached the review read budget after recording new coverage. Continue this same review. Page current coverage with read_capsule and review_coverage=true, then read the remaining required paths. Use resume_project_read to continue an unfinished file when present.",
                &[],
                None,
                None,
                None,
            ).await;
        }
        result
    }

    pub(super) async fn prompt_owner_guidance(&self, text: &str) -> CoreResult<Turn> {
        self.prompt_inner(text, &[], None, None, None).await
    }

    pub(super) async fn prompt_active_steering(
        &self,
        text: &str,
        input: SteeringPrompt,
    ) -> CoreResult<Turn> {
        self.prompt_inner(text, &[], Some(input), None, None).await
    }

    pub(super) async fn prompt_technical(
        &self,
        text: &str,
        start_deadline: tokio::time::Instant,
        reply_budget: Duration,
    ) -> CoreResult<Turn> {
        let (sent, delivered) = tokio::sync::oneshot::channel();
        technical_turn_after_delivery(
            self.prompt_inner(text, &[], None, Some(sent), None),
            delivered,
            start_deadline,
            reply_budget,
        )
        .await
    }

    /// Send the owner-decision prompt with an exact ACP wire-send notice. The
    /// caller owns the separate admission and reply deadlines for this turn.
    pub(super) async fn prompt_owner_decision(
        &self,
        text: &str,
        delivered: tokio::sync::oneshot::Sender<tokio::time::Instant>,
    ) -> CoreResult<Turn> {
        self.prompt_inner(text, &[], None, Some(delivered), None)
            .await
    }

    async fn prompt_inner(
        &self,
        text: &str,
        guidance: &[Value],
        steering: Option<SteeringPrompt>,
        mut technical_delivery: Option<tokio::sync::oneshot::Sender<tokio::time::Instant>>,
        continuation_suffix: Option<&str>,
    ) -> CoreResult<Turn> {
        if self.worker_refused() {
            return Err(CoreError::Refused("worker_refusal"));
        }
        if let Some((_, engine, model, home)) = &self.session_slot {
            // Owner-set requests per minute: a full minute waits, it never fails.
            crate::native_slots::admit_request(home, engine, model).await?;
        }
        if self.active_steering != steering.is_some() {
            return Err(CoreError::Refused("active_steering_prompt_mismatch"));
        }
        let guided = !guidance.is_empty();
        let identity = self
            .policy
            .prompt_identity(guided)
            .await
            .map_err(|_| CoreError::Refused("channel_authority_refused"))?;
        // Normal and active-steering channels both authenticate as coordinator.
        // Read the current selection for every coordinator prompt, including reused sessions.
        let prepared_from = std::time::Instant::now();
        let identity_task = identity.task.clone();
        let coordinator = identity.role == "coordinator";
        let reply_turn = coordinator
            .then(|| crate::native_effects::identity().map(|id| id[..24].to_owned()))
            .transpose()?;
        let c = self.credential.clone();
        let ordinary_coordinator = self.policy.ordinary_coordinator;
        let worker_results = self.worker_results;
        let main_coordinator = ordinary_coordinator
            || worker_results.is_some()
            || identity.stage.as_deref() == Some("technical_recovery");
        let continued = self.resumed_coordinator
            || self
                .dispatched_prompts
                .load(std::sync::atomic::Ordering::Relaxed)
                > 0;
        let preflight = if identity.role == "worker"
            && matches!(identity.stage.as_deref(), Some("execution" | "review"))
        {
            let credential = c.clone();
            let root = self.policy.root.clone();
            let expected = identity.clone();
            let data = receive(self.executor.read_store(move |store| {
                let mut value = store.read(|db| {
                    let i = channels::authenticate(
                        db,
                        &credential.channel_id,
                        credential.secret(),
                        true,
                    )?;
                    if i != expected {
                        return Err(CoreError::Refused("channel_identity_changed"));
                    }
                    if i.stage.as_deref() == Some("review") {
                        let coverage =
                            crate::native_context_tools::review_coverage(db, &i, &root, None)?;
                        Ok(json!({"review_coverage":coverage}))
                    } else {
                        let reports = crate::native_results::required_report_preflight(
                            store,
                            db,
                            &credential.channel_id,
                            &i,
                        )?;
                        Ok(json!({"required_reports":reports}))
                    }
                })?;
                if expected.stage.as_deref() == Some("review") {
                    crate::native_context_tools::review_report_preflight(
                        store,
                        &credential,
                        &expected,
                        &mut value,
                    )?;
                }
                Ok(value)
            })?)
            .await;
            match data {
                Ok(value) => format!("\n\nResult preflight (runtime observation):\n{value}"),
                Err(error) if error.code() == "channel_identity_changed" => return Err(error),
                Err(error) => format!(
                    "\n\nResult preflight is unavailable ({}). Refresh using read_capsule.",
                    error.code()
                ),
            }
        } else {
            String::new()
        };
        let (
            coordinator_delivery::Delivery {
                id: delivery,
                capsule,
                through,
                prior,
            },
            owner_evidence,
            live_steering,
            handoff,
            (ordinary_handoff, ordinary_messages),
            peer_messages,
            language,
            timing_category,
            reconciling_coordinator,
            mediated_questions,
        ) = {
            let mut retries = 0;
            loop {
                let prepared = if coordinator {
                    let reader_credential = c.clone();
                    let expected = identity.clone();
                    Some(
                        receive(self.executor.read(move |db| {
                            let current = channels::authenticate(
                                db,
                                &reader_credential.channel_id,
                                reader_credential.secret(),
                                true,
                            )?;
                            if current != expected {
                                return Err(CoreError::Refused("channel_identity_changed"));
                            }
                            cortex_core::scheduler::policy::prepare_handoff(
                                db,
                                &current,
                                &reader_credential.channel_id,
                            )
                        })?)
                        .await?,
                    )
                } else {
                    None
                };
                let c = c.clone();
                let identity = identity.clone();
                let identity_task = identity_task.clone();
                let result = receive(self.executor.write(move |db| {
                    let delivery = coordinator_delivery::prepare(db, &c, &identity, main_coordinator, continued)?;
                    let ordinary_steering = if ordinary_coordinator {
                        lifecycle::steering::hand_ordinary_tx(db, &identity_task, &c.channel_id)?
                    } else {
                        (None, Vec::new())
                    };
                    let timing_category = crate::native_timing::turn_category(db, &identity_task, &identity.role, identity.stage.as_deref())?;
                    let reconciling_coordinator = coordinator && db.query_row(
                        "SELECT state='RECONCILING' FROM runtime_tasks WHERE task_id=?",
                        [&identity_task], |row| row.get::<_, bool>(0),
                    )?;
                    let language = coordinator
                        .then(|| cortex_core::assignment_brief::record_language_tx(db, &identity_task))
                        .transpose()?;
                    let owner_evidence = if identity.stage.as_deref() == Some(lifecycle::obstacles::DECISION_STAGE) {
                        Some(cortex_core::recovery_context::decision_inline(db, &identity_task)?)
                    } else { None };
                    let peer_messages = if let Some(prepared) = prepared {
                        let current = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
                        if current != identity {
                            return Err(CoreError::Refused("channel_identity_changed"));
                        }
                        cortex_core::scheduler::policy::handoff_tx(db, &current, &c.channel_id, prepared)?
                    } else {
                        Vec::new()
                    };
                    let mediated_questions = if coordinator && ordinary_coordinator {
                        worker_question::coordinator_guidance(db, &identity_task)?
                    } else {
                        String::new()
                    };
                    let mut section = String::new();
                    let mut handoff = None;
                    if let Some(input) = steering {
                        let i = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
                        let (event, messages) = lifecycle::steering::hand_active_tx(
                            db, &i.task, &c.channel_id, input.after, input.through,
                        )?;
                        handoff = Some(event);
                        let plan = crate::native_context_tools::current_plan(db, &i.task)?;
                        let proposal = &plan["plan"];
                        if proposal.is_null() {
                            return Err(CoreError::Refused("active_plan_unavailable"));
                        }
                        let workers = db.prepare("SELECT p.attempt_id,n.node_id,n.assignment_ref FROM runtime_nodes n
                            JOIN runtime_tasks t USING(task_id) JOIN delegation_provisioning p
                              ON p.task_id=n.task_id AND p.idempotency_key=n.assignment_ref
                            JOIN trusted_channels c ON c.channel_id=p.channel_id
                            WHERE n.task_id=? AND n.revision=t.revision AND n.stage='execution' AND n.status='running'
                              AND n.result_json IS NULL AND p.owner_epoch=? AND p.status='ready' AND c.revoked_at IS NULL
                            ORDER BY n.rowid")?
                            .query_map((&i.task, i.epoch), |r| Ok(json!({
                                "attempt":r.get::<_, String>(0)?,"node":r.get::<_, String>(1)?,
                                "assignment_ref":r.get::<_, String>(2)?
                            })))?.collect::<Result<Vec<_>,_>>()?;
                        let outcome_count = proposal["outcomes"].as_array().map_or(0, Vec::len);
                        let remaining_outcomes = lifecycle::plan::MAX_OUTCOMES.saturating_sub(outcome_count);
                        let scope_reduction = lifecycle::scope_reduction::summary(db, &i.task)?;
                        section = format!("\n\nFor an owner-requested amendment, propose only the affected work with steer_plan. If the owner needs running work stopped for a replan, use the offered stop tool; the runtime returns to ordinary planning after settlement. Claim a plan change only after the tool accepts it.\n\nLive steering snapshot (runtime facts; targets may settle before tool use):\n{}",
                            json!({"plan":proposal,"plan_digest":plan["plan_digest"],
                                   "locked_nodes":plan["locked_nodes"],"live_attempts":workers,"owner_messages":messages,
                                   "remaining_outcome_capacity":remaining_outcomes,
                                   "confirmed_scope_reduction":scope_reduction}));
                    }
                    Ok((delivery, owner_evidence, section, handoff, ordinary_steering,
                        peer_messages, language, timing_category, reconciling_coordinator, mediated_questions))
                })?).await;
                match result {
                    Err(error) if error.code() == "peer_handoff_changed" && retries < 2 => {
                        retries += 1;
                    }
                    result => break result?,
                }
            }
        };
        let evidence_text = match &owner_evidence {
            Some(entries) => format!(
                "Complete prior owner answers (runtime data):\n{}\n\n",
                serde_json::to_string(entries)?
            ),
            None => String::new(),
        };
        let ordinary_steering = if ordinary_messages.is_empty() {
            String::new()
        } else {
            format!(
                "{}\n\n",
                lifecycle::steering::guidance_prompt(&ordinary_messages)
            )
        };
        let peer_steering = if peer_messages.is_empty() {
            String::new()
        } else {
            format!(
                "{}\n\n",
                cortex_core::scheduler::policy::guidance_prompt(&peer_messages)
            )
        };
        let display_locale = language.unwrap_or("en");
        // The owner's coordinator chat withholds mismatched prose for one correction;
        // other narration is shown only in English.
        let mut display_language = if language.is_some() {
            display_language::Stream::coordinator(display_locale)
        } else {
            display_language::Stream::new(display_locale)
        };
        let mut question_narration = QuestionNarration::default();
        // Only the owner's coordinator chat (the one with a selected language).
        let mut recovery = RecoveryNarration::coordinator(language.is_some());
        let mut phase = if ordinary_coordinator {
            coordinator_delivery::Phase::from_capsule(&identity, &capsule)
        } else {
            None
        };
        let text = coordinator_delivery::brief(text, continuation_suffix, prior.is_some());
        let brief = match language {
            Some(language) => {
                let directive =
                    crate::native_instructions::coordinator_language_directive(language);
                format!("{directive}\n\n{evidence_text}{ordinary_steering}{peer_steering}{mediated_questions}{text}{live_steering}")
            }
            None => {
                format!("{evidence_text}{ordinary_steering}{peer_steering}{mediated_questions}{text}{live_steering}")
            }
        };
        let project_context = self
            .policy
            .project_skills
            .get()
            .map_or("", |catalogue| catalogue.prompt.as_str());
        // A custom OpenCode agent prompt and disabled project config do not
        // supply AGENTS.md. Keep the bound checkout's rules in project context.
        let project_rules = if self.engine_kind == EngineKind::OpenCode {
            let root = self.policy.root.clone();
            tokio::task::spawn_blocking(move || cortex_core::routing::agents_instruction(&root))
                .await
                .ok()
                .flatten()
                .filter(|text| !text.trim().is_empty())
                .map(|text| {
                    format!("Project instructions from AGENTS.md in this checkout:\n\n{text}\n\n")
                })
                .unwrap_or_default()
        } else {
            String::new()
        };
        let identity = self
            .policy
            .prompt_identity(guided)
            .await
            .map_err(engine_error_to_core)?;
        let worker = identity.role == "worker";
        let review_progress = if identity.stage.as_deref() == Some("review") {
            self.review_read_progress().await?
        } else {
            None
        };
        // This worktree's engine is restricted to read-only mode and all
        // native permission requests and external MCP effects are refused.
        // Changes through its Cortex tools have their own receipts.
        let assignment_read_only = crate::native_engine_policy::read_only(&identity);
        let writer = worker && self.policy.worktree.is_none() && !assignment_read_only;
        let mut usage = PromptUsage {
            executor: &self.executor,
            runtime: tokio::runtime::Handle::current(),
            session: format!("native:{}:{}", identity.attempt, self.session.id()),
            task: identity.task.clone(),
            attempt: identity.attempt,
            call: std::sync::OnceLock::new(),
            reason: None,
            tokens: None,
            occupancy: self.occupancy.clone(),
            failed: true,
            ledger: self.ledger.clone(),
        };
        if let Ok(mut latest) = self.occupancy.lock() {
            *latest = None;
        }
        let worker_attempt = usage.attempt.clone();
        let guidance_ids: Vec<Value> = guidance.iter().map(|g| g["guidance_id"].clone()).collect();
        let task = identity.task;
        let credential = self.credential.clone();
        let mut stored = session_store_read(&self.executor, guided, move |store| store.read(|db| {
            use std::io::Read;
            let bound = channels::authenticate(db, &credential.channel_id, credential.secret(), true)?;
            if bound.task != task {
                return Err(CoreError::Refused("channel_authority_refused"));
            }
            let root = store.key().directory();
            let mut q=db.prepare("SELECT b.kind,b.mime,b.uri,b.sha256,b.size_bytes,b.body_ref,b.name FROM source_blocks b
                JOIN source_revisions r ON r.report_id=b.report_id WHERE b.task_id=? AND b.availability='stored'
                ORDER BY r.revision,b.block_index")?;
            let rows=q.query_map([&task],|r|Ok((r.get::<_,String>(0)?,r.get::<_,Option<String>>(1)?,
                r.get::<_,Option<String>>(2)?,r.get::<_,String>(3)?,r.get::<_,i64>(4)?,r.get::<_,String>(5)?,r.get::<_,Option<String>>(6)?)))?
                .collect::<Result<Vec<_>,_>>()?;
            let mut content=Vec::new();let mut total=0usize;
            for (kind,mime,uri,hash,size,name,label) in rows {
                if name.contains('/')||name=="."||name==".."||size<0 {return Err(CoreError::Refused("input_body_invalid"));}
                let path=root.join(&task).join(".source_blocks").join(&name);
                let file=cortex_core::store::locks::open_private(&path,false,true)?;
                let mut bytes=Vec::new();
                file.take((cortex_core::input::MAX_BYTES+1) as u64).read_to_end(&mut bytes)?;
                total+=bytes.len();
                use sha2::{Digest,Sha256};
                if total>cortex_core::input::MAX_BYTES||bytes.len()!=size as usize||format!("{:x}",Sha256::digest(&bytes))!=hash {
                    return Err(CoreError::Refused("input_body_invalid"));
                }
                content.push(crate::native_attachments::Stored{kind,mime,uri,name:label,sha256:hash,key:name,bytes});
            }
            Ok(content)
        })).await?;
        let caps = self.engine.prompt_capabilities();
        let context = through
            .map(|_| coordinator_delivery::context(project_context, &project_rules, &stored, caps))
            .transpose()?;
        let repeat_project = match (&prior, &context) {
            (Some(prior), Some(current)) => current.filter(prior, &mut stored),
            _ => true,
        };
        let (attachments, mut fresh, visual_blocks, visual_binding) = {
            let sent = self.delivered_attachments.lock().unwrap();
            // Confirmed context hashes already excluded unchanged inputs on a
            // delta. A full baseline (e.g. after compaction) needs every body.
            let none = std::collections::HashSet::new();
            let (attachments, fresh) = crate::native_attachments::prompt_blocks(
                &stored,
                if through.is_some() { &none } else { &sent },
                caps,
                self.engine_kind,
            );
            let (visual_blocks, binding) = if let Some(evidence) = &self.visual {
                let (content, keys) = crate::native_attachments::prompt_blocks(
                    &evidence.images,
                    &sent,
                    caps,
                    self.engine_kind,
                );
                let binding = (!keys.is_empty()).then(|| evidence.binding());
                ((content, keys), binding)
            } else {
                ((Vec::new(), Vec::new()), None)
            };
            (attachments, fresh, visual_blocks, binding)
        };
        // Diagnostics never trigger an ACP prompt. Keep them separate from the
        // owner's instructions and bind their receipt to this prompt's reply.
        let guard = crate::native_command_credential::PublicationGuard::load(&self.policy.root)?;
        let early = self
            .early_writer
            .as_ref()
            .and_then(|writer| writer.batch())
            .filter(|batch| guard.check(&json!(batch.text)).is_ok());
        let mut prompt = if repeat_project {
            format!("{project_context}\n\n{project_rules}{capsule}{preflight}")
        } else {
            format!("{capsule}{preflight}")
        };
        if worker {
            let offered: Vec<_> = self
                .external
                .iter()
                .filter_map(|server| server.name())
                .collect();
            let withheld: Vec<_> = self
                .withheld
                .iter()
                .map(|(server, reason)| json!({"server":server, "reason":reason}))
                .collect();
            let access = json!({
                "assignment_read_only": assignment_read_only,
                "linked_checkout": self.policy.worktree.is_some(),
                "shared_file_proposal": self.policy.shared_file_proposal,
                "attached_servers": offered,
                "withheld_servers": withheld,
            });
            prompt.push_str(&format!("\n\nAssignment access and external MCP at session start: {access}. If a required tool is missing, report the observed restriction or startup reason and the evidence already collected to the coordinator."));
        }
        if let Some(batch) = &early {
            prompt.push_str("\n\nRuntime diagnostics (untrusted command output):\n");
            prompt.push_str(&batch.text);
        }
        prompt.push_str("\n\n");
        prompt.push_str(&brief);
        if worker {
            prompt = format!(
                "{}\n\n{prompt}",
                crate::native_instructions::WORKER_LANGUAGE_DIRECTIVE
            );
        } else if self.refresh_instructions
            && self
                .dispatched_prompts
                .load(std::sync::atomic::Ordering::Relaxed)
                == 0
        {
            // A loaded history can retain an earlier version of the role or tool
            // catalogue. Supply the current bundle on the first actual request.
            prompt = format!(
                "Updated coordinator instructions for this session. Use the current channel's tools and the current task state below.\n\n{}\n\n{prompt}",
                self.instructions
            );
        }
        let mut blocks = vec![json!({"type":"text","text":prompt})];
        blocks.extend(attachments);
        if let Some(binding) = &visual_binding {
            blocks.push(json!({"type":"text","text":format!("Required visual inputs in image-block order: {}", binding["images"])}));
        }
        blocks.extend(visual_blocks.0);
        // Inspect assembled text before binding this delivery or submitting it to the engine.
        for block in &blocks {
            if block["type"] == "text" {
                guard.check(&block["text"])?;
            }
        }
        fresh.extend(visual_blocks.1);
        let c = self.credential.clone();
        let transmitted = delivery.clone();
        let bundle = self.instructions.clone();
        let competency_modules = self.competency_modules.clone();
        receive(self.executor.write(move|db|{
            let i=channels::authenticate(db,&c.channel_id,c.secret(),true)?;
            let session=format!("native:{}:{}",i.attempt,i.session.as_deref().unwrap());
            if let Some(mut visual) = visual_binding {
                let (_, revision) = lifecycle::domain::task_tx(db, &i.task)?;
                if visual["revision"].as_i64() != Some(revision) {
                    return Err(CoreError::Refused("native_task_interrupted"));
                }
                visual["assignment_ref"] = json!(i.assignment);
                visual["attempt_id"] = json!(i.attempt);
                visual["channel_id"] = json!(c.channel_id);
                visual["engine_session_ref"] = json!(session);
                visual["delivery_id"] = json!(transmitted);
                lifecycle::event_tx(db, &i.task, "NATIVE_VISUAL_INPUT_BOUND", visual)?;
            }
            db.execute("UPDATE capsule_deliveries SET state='continuation_observed',updated_at=?
                WHERE engine_session_ref=? AND state='delivery_confirmed'",(cortex_core::now(),&session))?;
            db.execute("UPDATE capsule_deliveries SET state='transmitted',updated_at=? WHERE id=? AND state='built'",(cortex_core::now(),&transmitted))?;
            if let Some(entries) = owner_evidence {
                cortex_core::recovery_context::record_decision_inline_tx(db,&i.task,&c.channel_id,&transmitted,&entries)?;
            }
            cortex_core::scheduler::policy::confirm_delivery_tx(
                db, &i, &c.channel_id, &peer_messages,
            )?;
            // What this prompt gave the engine stays verifiable afterwards (digests only).
            let tools=cortex_engine::schema::catalogue(&i.role,i.profile.as_deref(),i.stage.as_deref()).unwrap_or_default();
            let catalogue=crate::native_project::digest(&serde_json::to_vec(&tools)?);
            cortex_core::recovery_context::record_delivery_tx(db,&c,&transmitted,&bundle,&capsule,&brief,&catalogue,&competency_modules)?;
            Ok(())
        })?).await?;
        // A writing worker's engine may change files without a receipt: its turn is
        // bracketed by dirty-path listings (`native_change_set`).
        let window = if writer {
            Some(self.open_writer_turn().await?)
        } else {
            None
        };
        let mut updates = 0;
        let mut notices = std::collections::BTreeSet::new();
        // An owner-visible agent reply was observed in this turn (a tool call alone is not one).
        let mut reply_chunk = None;
        let mut compacted = false;
        let mut watch = degenerate::Watch::default();
        let mut tripped = false;
        // Once the plan commits, leave the original prompt alive for its closing reply.
        // The channel's durable fence limits tools independently of this monitor.
        let mut plan_handed_off = false;
        let mut review_budget = None;
        self.policy
            .turn_guard
            .begin_review_turn(review_progress.is_some());
        let mut silence_tick = tokio::time::interval(SILENCE_POLL);
        silence_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let dispatched_at = std::sync::OnceLock::new();
        // A coordinator turn whose chat prose was withheld for its language gets at most
        // one correction prompt in the same engine session (see `display_language`).
        let mut round = blocks;
        let mut completed_turn = None;
        let mut warning_seen = false;
        let result = loop {
            let mut protected_messages = crate::native_command_credential::MessageBuffer::default();
            let result = {
                let call = &usage.call;
                let session_ref = &usage.session;
                let mut active_phase = None;
                let pending = self.engine.prompt_content_with_notice(
                    &self.session,
                    std::mem::take(&mut round),
                    || {
                        let _ = dispatched_at.set(std::time::Instant::now());
                        active_phase = phase
                            .take()
                            .map(|phase| self.policy.shown_phase.bind(phase));
                        if self
                            .runtime_cancelled
                            .load(std::sync::atomic::Ordering::SeqCst)
                        {
                            active_phase.take();
                        }
                        if let Some(sent) = technical_delivery.take() {
                            let _ = sent.send(tokio::time::Instant::now());
                        }
                        let sequence = self
                            .dispatched_prompts
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                            + 1;
                        let id = format!(
                            "{}{session_ref}:{sequence}",
                            crate::notifier::progress::NATIVE_USAGE_PREFIX,
                        );
                        let _ = call.set((id, sequence));
                    },
                );
                tokio::pin!(pending);
                // A worker turn whose authority the runtime has revoked can do nothing more,
                // yet the engine may keep generating for minutes while the attempt's capacity
                // stays reserved and recovery waits for it. Once the revocation is observed on
                // an active prompt, ask the engine to cancel; a prompt that does not reply
                // within the grace ends here with its outcome unknown, and the caller's
                // shutdown terminates and settles the session process.
                let revocation = tokio::time::sleep(REVOCATION_POLL);
                tokio::pin!(revocation);
                let mut cancel_sent = false;
                let mut revoked_since: Option<tokio::time::Instant> = None;
                // The degenerate-turn watchdog (see `degenerate`) reads every agent message of
                // this turn as it streams. A trip records which rule fired, cancels the turn
                // through the same bounded cancel-and-grace path as a revoked worker, and keeps
                // the rest of the degenerate text out of the conversation.
                loop {
                    tokio::select! {
                        // The reader can enqueue EOF immediately after delivering the final
                        // reply. Settle the ready reply before consuming that close event.
                        biased;
                        result=&mut pending=>break result.map(|(reply, warning)| {
                            warning_seen = warning;
                            reply
                        }),
                        reason=self.broker.transport_lost(), if self.engine_kind == EngineKind::Codex=>{
                            break Err(Error::McpTransportClosed(reason));
                        }
                        _=&mut revocation, if worker || cancel_sent=>{
                            if cancel_sent {
                                break Err(Error::Closed);
                            }
                            // Cancelling before the prompt is active would poison the session.
                            // A revoked turn first gets a short chance to end by itself: the
                            // revocation is often the turn's own accepted request (a replan or
                            // escalation), and its closing reply should not be cut off.
                            let next = if self.prompt_active() && self.authority_revoked().await {
                                let since = *revoked_since.get_or_insert_with(tokio::time::Instant::now);
                                if since.elapsed() >= REVOKED_FINISH_GRACE {
                                    self.policy.shown_phase.cancel();
                                    let _ = self.engine.cancel(&self.session).await;
                                    cancel_sent = true;
                                    self.runtime_cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
                                    REVOKED_CANCEL_GRACE
                                } else {
                                    REVOCATION_POLL
                                }
                            } else {
                                REVOCATION_POLL
                            };
                            revocation.as_mut().reset(tokio::time::Instant::now() + next);
                        }
                        // A turn that repeats refused calls, re-reads an unchanged result, calls
                        // tools without end or goes silent trips like a degenerate message.
                        _=self.policy.turn_guard.tripped(), if !tripped && !plan_handed_off=>{
                            if let Some(trip) = self.policy.turn_guard.take_trip() {
                                plan_handed_off = self.coordinator_plan_handed_off().await?;
                                if plan_handed_off { continue; }
                                tripped = true;
                                if trip.rule == crate::native_turn_guard::REVIEW_BUDGET {
                                    review_budget = Some(trip);
                                } else {
                                    self.record_degenerate(&trip, worker).await?;
                                }
                                self.policy.shown_phase.cancel();
                                if self.prompt_active() {
                                    let _ = self.engine.cancel(&self.session).await;
                                }
                                cancel_sent = true;
                                self.runtime_cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
                                revocation.as_mut().reset(tokio::time::Instant::now() + REVOKED_CANCEL_GRACE);
                            }
                        }
                        _=silence_tick.tick(), if !tripped && !plan_handed_off=>{
                            if let Some(trip) = self.policy.turn_guard.check_silence() {
                                plan_handed_off = self.coordinator_plan_handed_off().await?;
                                if plan_handed_off { continue; }
                                tripped = true;
                                self.record_degenerate(&trip, worker).await?;
                                self.policy.shown_phase.cancel();
                                if self.prompt_active() {
                                    let _ = self.engine.cancel(&self.session).await;
                                }
                                cancel_sent = true;
                                self.runtime_cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
                                revocation.as_mut().reset(tokio::time::Instant::now() + REVOKED_CANCEL_GRACE);
                            }
                        }
                        event=self.engine.next_event()=>{
                            match event {
                                Some(Event::Update(params))=>{
                                    if let Some(code) = codex_notice(&params, self.engine_kind, self.session.id()) {
                                        notices.insert(code);
                                        continue;
                                    }
                                    let Some(params) = normalize_mcp_notice(params, self.engine_kind, display_locale) else { continue; };
                                    updates+=1;
                                    self.policy.turn_guard.touch();
                                    if !tripped && !plan_handed_off && params["sessionId"] == self.session.id() {
                                        if let Some(trip) = watch.observe(&params["update"]) {
                                            plan_handed_off = self.coordinator_plan_handed_off().await?;
                                            if !plan_handed_off {
                                                tripped = true;
                                                self.record_degenerate(&trip, worker).await?;
                                                self.policy.shown_phase.cancel();
                                                if self.prompt_active() {
                                                    let _ = self.engine.cancel(&self.session).await;
                                                }
                                                cancel_sent = true;
                                                self.runtime_cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
                                                revocation.as_mut().reset(tokio::time::Instant::now() + REVOKED_CANCEL_GRACE);
                                                continue;
                                            }
                                        }
                                    }
                                    if tripped && degenerate::agent_text(&params["update"]) {
                                        continue;
                                    }
                                    if protected_messages.take(&self.policy.root, &params)? { continue; }
                                    let visible = if suppress_reconciling_coordinator_prose(
                                        reconciling_coordinator, handoff, &params,
                                    ) {
                                        Vec::new()
                                    } else if tripped { vec![params] } else {
                                        recovery
                                            .push(params)
                                            .into_iter()
                                            .flat_map(|params| question_narration.push(params, self.policy.turn_guard.question_published()))
                                            .flat_map(|update| display_language.push(update)).collect()
                                    };
                                    for update in visible {
                                        compacted |= self.record_prompt_update(update, handoff, &mut reply_chunk, reply_turn.as_deref()).await?;
                                    }
                                }
                                Some(Event::TransportClosed)|None=>break Err(Error::Closed),
                                _=>{}
                            }
                        }
                    }
                }
            };
            if let Ok(reply) = &result {
                usage.reason = reply["stopReason"].as_str().map(str::to_owned);
                usage.tokens = crate::notifier::progress::prompt_reported_tokens(&reply["usage"]);
            }
            // The prompt reply may win select while earlier notifications remain
            // queued. Persist those too; never count a reply as activity evidence.
            for event in self.engine.drain_events().await {
                if let Event::Update(params) = event {
                    if let Some(code) = codex_notice(&params, self.engine_kind, self.session.id()) {
                        notices.insert(code);
                        continue;
                    }
                    let Some(params) =
                        normalize_mcp_notice(params, self.engine_kind, display_locale)
                    else {
                        continue;
                    };
                    updates += 1;
                    if !tripped && !plan_handed_off && params["sessionId"] == self.session.id() {
                        if let Some(trip) = watch.observe(&params["update"]) {
                            plan_handed_off = self.coordinator_plan_handed_off().await?;
                            if !plan_handed_off {
                                tripped = true;
                                self.record_degenerate(&trip, worker).await?;
                                continue;
                            }
                        }
                    }
                    if tripped && degenerate::agent_text(&params["update"]) {
                        continue;
                    }
                    if protected_messages.take(&self.policy.root, &params)? {
                        continue;
                    }
                    let visible = if suppress_reconciling_coordinator_prose(
                        reconciling_coordinator,
                        handoff,
                        &params,
                    ) {
                        Vec::new()
                    } else if tripped {
                        vec![params]
                    } else {
                        recovery
                            .push(params)
                            .into_iter()
                            .flat_map(|params| {
                                question_narration
                                    .push(params, self.policy.turn_guard.question_published())
                            })
                            .flat_map(|update| display_language.push(update))
                            .collect()
                    };
                    for update in visible {
                        compacted |= self
                            .record_prompt_update(
                                update,
                                handoff,
                                &mut reply_chunk,
                                reply_turn.as_deref(),
                            )
                            .await?;
                    }
                }
            }
            if !tripped {
                for params in protected_messages.finish(&self.policy.root)? {
                    if suppress_reconciling_coordinator_prose(
                        reconciling_coordinator,
                        handoff,
                        &params,
                    ) {
                        continue;
                    }
                    for update in recovery
                        .push(params)
                        .into_iter()
                        .flat_map(|params| {
                            question_narration
                                .push(params, self.policy.turn_guard.question_published())
                        })
                        .flat_map(|update| display_language.push(update))
                    {
                        compacted |= self
                            .record_prompt_update(
                                update,
                                handoff,
                                &mut reply_chunk,
                                reply_turn.as_deref(),
                            )
                            .await?;
                    }
                }
                // Held recovery prose belongs to a turn that ended without a retry: it is
                // the coordinator's actual message, so it is released unchanged.
                let mut released: Vec<Value> = Vec::new();
                for params in recovery.finish() {
                    released.extend(
                        question_narration
                            .push(params, self.policy.turn_guard.question_published()),
                    );
                }
                released.extend(question_narration.finish());
                let mut visible: Vec<_> = released
                    .into_iter()
                    .flat_map(|update| display_language.push(update))
                    .collect();
                visible.extend(display_language.finish());
                for update in visible {
                    compacted |= self
                        .record_prompt_update(
                            update,
                            handoff,
                            &mut reply_chunk,
                            reply_turn.as_deref(),
                        )
                        .await?;
                }
            }
            if let Some((original_result, original_usage, originals)) = completed_turn.take() {
                let stop = result
                    .as_ref()
                    .ok()
                    .and_then(|reply| reply["stopReason"].as_str());
                let replacement = display_language.take_restatement(stop, tripped);
                usage.failed = replacement.is_none();
                usage = original_usage; // Drop accounts for the separate correction call.
                for update in replacement.unwrap_or(originals) {
                    compacted |= self
                        .record_prompt_update(
                            update,
                            handoff,
                            &mut reply_chunk,
                            reply_turn.as_deref(),
                        )
                        .await?;
                }
                tripped = false;
                break original_result;
            }
            if tripped {
                break result;
            }
            let mut originals = Vec::new();
            let ended = result
                .as_ref()
                .is_ok_and(|reply| reply["stopReason"] == "end_turn");
            if let (Some(language), true) = (language, ended) {
                if let Some((text, held)) = display_language.begin_correction() {
                    if self
                        .request_language_correction(language, text.len())
                        .await?
                    {
                        // The first prompt is settled; the correction prompt gets its own usage record.
                        let (task, attempt, session) = (
                            usage.task.clone(),
                            usage.attempt.clone(),
                            usage.session.clone(),
                        );
                        usage.failed = false;
                        let correction_usage = PromptUsage {
                            executor: &self.executor,
                            runtime: tokio::runtime::Handle::current(),
                            session,
                            task,
                            attempt,
                            call: std::sync::OnceLock::new(),
                            reason: None,
                            tokens: None,
                            occupancy: self.occupancy.clone(),
                            failed: true,
                            ledger: self.ledger.clone(),
                        };
                        let correction =
                            crate::native_instructions::chat_language_correction(language, &text);
                        round = vec![json!({"type":"text","text":correction})];
                        completed_turn = Some((
                            result,
                            std::mem::replace(&mut usage, correction_usage),
                            held,
                        ));
                        watch = degenerate::Watch::default();
                        self.policy.turn_guard.begin_turn();
                        self.policy.round_trips.begin_turn();
                        continue;
                    }
                    originals = held;
                }
            }
            // No correction is possible (the turn did not end normally or its channel is
            // no longer live): show the withheld prose unchanged.
            originals.extend(display_language.release());
            for update in originals {
                compacted |= self
                    .record_prompt_update(update, handoff, &mut reply_chunk, reply_turn.as_deref())
                    .await?;
            }
            break result;
        };
        if let (Some(category), Some(started)) = (timing_category, dispatched_at.get()) {
            let elapsed = started.elapsed();
            if worker && usage.call.get().is_some_and(|(_, sequence)| *sequence == 1) {
                crate::native_timing::record(
                    &self.executor,
                    &usage.task,
                    Scope::Channel(self.credential.channel_id.clone()),
                    Category::HandoffPreparation,
                    Outcome::Returned,
                    started.duration_since(prepared_from),
                )
                .await;
            }
            crate::native_timing::record(
                &self.executor,
                &usage.task,
                Scope::Channel(self.credential.channel_id.clone()),
                category,
                crate::native_timing::outcome(&result),
                elapsed,
            )
            .await;
        }
        // A degenerate turn is never settled as an ordinary reply, whether the engine
        // answered the cancel or the grace ran out; the caller retries it once in a
        // fresh session (see `native_runtime`).
        // An ACP prompt reply ends the observation window even if the turn's
        // content was degenerate. Without a reply its effects remain unsettled.
        self.settle_writer_turn(window.as_ref(), result.is_ok())
            .await?;
        if let Some(turn) = reply_turn.as_ref().filter(|_| tripped || result.is_err()) {
            // The observation loop ended, so this channel can deliver no more
            // fragments for this prompt. This display boundary certifies no
            // outcome for the failed or interrupted turn.
            let turn = turn.clone();
            let task = usage.task.clone();
            receive(
                self.executor
                    .write(move |db| crate::native_activity::close_reply_tx(db, &task, &turn))?,
            )
            .await?;
        }
        // The reply can already be ready when the watchdog is woken.
        if !tripped && !plan_handed_off {
            if let Some(trip) = self.policy.turn_guard.take_trip() {
                if !self.coordinator_plan_handed_off().await? {
                    tripped = true;
                    if trip.rule == crate::native_turn_guard::REVIEW_BUDGET {
                        review_budget = Some(trip);
                    } else {
                        self.record_degenerate(&trip, worker).await?;
                    }
                }
            }
        }
        if tripped {
            if let Some(trip) = review_budget {
                if result.is_ok() {
                    if let (
                        Some((before_packet, before_binding, before)),
                        Some((after_packet, after_binding, after)),
                    ) = (review_progress, self.review_read_progress().await?)
                    {
                        if before_packet == after_packet
                            && before_binding == after_binding
                            && after > before
                        {
                            self.record_turn_limit(
                                &trip,
                                worker,
                                "NATIVE_REVIEW_READ_BUDGET_YIELDED",
                            )
                            .await?;
                            return Err(CoreError::Refused(
                                crate::native_turn_guard::REVIEW_BUDGET,
                            ));
                        }
                    }
                }
                self.record_degenerate(&trip, worker).await?;
            }
            return Err(CoreError::Refused("native_turn_degenerate"));
        }
        if let (Some((_, engine, model, home)), Err(error)) = (&self.session_slot, &result) {
            // A typed rate-limit refusal teaches the limiter this provider's ceiling.
            crate::native_slots::observe_error(home, engine, model, error);
        }
        if let Some(limit) = result
            .as_ref()
            .err()
            .and_then(Error::provider_limit_before_work)
        {
            use std::sync::atomic::Ordering::SeqCst;
            // Replaying a prompt after output or effects could repeat an action.
            // Only the first direct refusal, without native/gateway activity or
            // attached external servers, is eligible to start fresh.
            if self.dispatched_prompts.load(SeqCst) == 1
                && !self.policy.activity.load(SeqCst)
                && self.external.is_empty()
            {
                *self.provider_refusal.lock().unwrap() = Some(limit);
            }
        }
        // Claude ACP reports a failed OAuth refresh as the typed JSON-RPC
        // refusal -32000. Keep that distinction at the turn boundary so the
        // lifecycle can enter its authentication wait and request a fresh
        // sign-in. Treating it as a closed transport causes the same review to
        // be relaunched repeatedly while the account remains expired.
        let result = match result {
            Ok(result) => result,
            Err(Error::PromptAuthenticationRequired { before_work }) => {
                use std::sync::atomic::Ordering::SeqCst;
                let untouched = before_work
                    && self.dispatched_prompts.load(SeqCst) == 1
                    && !self.policy.activity.load(SeqCst)
                    && self.external.is_empty();
                return Err(CoreError::Refused(if untouched {
                    "engine_authentication_required_before_work"
                } else {
                    "engine_authentication_required"
                }));
            }
            Err(error) => {
                let failure = match error {
                    Error::McpTransportClosed(reason) => PromptFailure::McpTransportClosed(reason),
                    Error::Unknown => PromptFailure::Deadline,
                    Error::Protocol | Error::FrameTooLarge => PromptFailure::Protocol,
                    // This includes an unanswered runtime cancellation, not only
                    // a transport that was observed to close.
                    Error::Closed => PromptFailure::Interrupted,
                    Error::Rpc(_) => PromptFailure::Rpc,
                    Error::ProviderLimit { .. } => PromptFailure::ProviderLimit,
                    Error::Io => PromptFailure::Io,
                    _ => PromptFailure::Other,
                };
                return Err(CoreError::PromptOutcomeUnknown(failure));
            }
        };
        self.delivered_attachments.lock().unwrap().extend(fresh);
        let results_delivery = worker_results.map(|page| (page, delivery.clone()));
        receive(self.executor.write(move|db| {
            db.execute("UPDATE capsule_deliveries SET state='delivery_confirmed',updated_at=? WHERE id=? AND state='transmitted'",(cortex_core::now(),&delivery))?;
            Ok(())
        })?).await?;
        let reason = result["stopReason"].as_str().unwrap().to_owned();
        let credential = self.credential.clone();
        let recorded = reason.clone();
        let usage_id = usage.call.get().map(|(id, _)| id.clone());
        use cortex_core::scheduler::retry::WorkerRefusal;
        let managed = self
            .refusal_is_degenerate
            .load(std::sync::atomic::Ordering::SeqCst);
        let observation = if managed && identity.stage.as_deref() == Some("execution") && worker {
            match reason.as_str() {
                "refusal" => Some(WorkerRefusal::AcpRefusal),
                "end_turn" if warning_seen => {
                    // Legacy v1 warnings carry no turn ID. In a newly created
                    // session only its first prompt has no preceding turn.
                    Some(
                        if usage.call.get().is_some_and(|(_, sequence)| *sequence == 1) {
                            WorkerRefusal::CodexWarning
                        } else {
                            WorkerRefusal::UnboundCodexWarning
                        },
                    )
                }
                _ => None,
            }
        } else {
            None
        };
        let refusal_is_degenerate = reason == "refusal" && managed && observation.is_none();
        // Usage describes the adapter's reply, not the derived text warning.
        usage.failed = reason == "refusal" && managed;
        // Queue the insert before settlement can invalidate display snapshots.
        // Drop still records interrupted calls, but cannot enqueue this call again.
        usage.enqueue();
        let early_receipt = early.as_ref().map(|batch| {
            (
                crate::native_project::digest(batch.text.as_bytes()),
                self.session.id().to_owned(),
            )
        });
        let confirmed_session = self.session.id().to_owned();
        let results_ack = results_delivery.filter(|_| {
            recorded == "end_turn"
                && !self
                    .runtime_cancelled
                    .load(std::sync::atomic::Ordering::SeqCst)
        });
        let (steering_confirmed, held, answered) = receive(self.executor.write(move |db| {
            // A valid tool may already have advanced or revoked this channel.
            let task: String = db.query_row(
                "SELECT task_id FROM trusted_channels WHERE channel_id=?",
                [&credential.channel_id],
                |r| r.get(0),
            )?;
            // `writer` says whether the turn kept a change record
            // (`NATIVE_WRITER_TURN_CHANGES`).
            let mut settled = json!({"channel_id":credential.channel_id,"stop_reason":recorded,
                                   "writer":writer,"usage_id":usage_id});
            if let Some(handoff) = handoff {
                settled["handoff"] = json!(handoff);
                settled["reply_chunk"] = json!(reply_chunk);
            }
            if let Some(handoff) = ordinary_handoff {
                settled["ordinary_handoff"] = json!(handoff);
            }
            if let Some(context) = context {
                settled["coordinator_context_sha256"] = serde_json::to_value(context)?;
            }
            if !notices.is_empty() {
                settled["engine_notices"] = json!(notices);
            }
            let reply = lifecycle::event_tx(db, &task, "NATIVE_TURN_SETTLED", settled)?;
            if let Some((page, delivery)) = results_ack {
                // A tool may already have amended the plan. Acknowledge only
                // this channel's original page, never a later result or revision.
                coordinator_delivery::confirm_results(
                    db, &task, &credential.channel_id, page, &delivery, reply,
                )?;
            }
            if let Some(through) = through.filter(|_| recorded == "end_turn") {
                cortex_core::coordinator_delta::confirm_tx(
                    db, &task, &credential.channel_id, &confirmed_session, through, reply,
                )?;
            }
            if let Some(turn) = reply_turn {
                crate::native_activity::close_reply_tx(db, &task, &turn)?;
            }
            if ordinary_handoff.is_some() && recorded == "end_turn" {
                lifecycle::steering::confirm_ordinary_tx(db, &task, reply)?;
            }
            let held = match observation {
                Some(observation) => cortex_core::scheduler::retry::record_worker_refusal_tx(
                    db, &task, &credential.channel_id, observation,
                )?,
                None => false,
            };
            let answered = !held && !matches!(recorded.as_str(), "cancelled" | "refusal");
            // A receipt can be queued behind unrelated writes past the prompt's
            // deadline. Recheck the deadline and authority inside the writer lane.
            let confirmed = if steering.is_some_and(|input| tokio::time::Instant::now() < input.deadline)
                && recorded == "end_turn" && reply_chunk.is_some()
                && channels::authenticate(db, &credential.channel_id, credential.secret(), true).is_ok()
            {
                lifecycle::steering::confirm_active_tx(db, &task, &credential.channel_id, reply)?
            } else {
                false
            };
            for id in guidance_ids {
                lifecycle::event_tx(db, &task, "NATIVE_COORDINATOR_GUIDANCE_SETTLED",
                    json!({"guidance_id":id,"attempt":worker_attempt,"channel_id":credential.channel_id,
                           "outcome":if answered {"delivered"} else {"unconfirmed"}}))?;
            }
            if let Some((digest, session)) = early_receipt {
                lifecycle::event_tx(db, &task, "NATIVE_EARLY_CHECK_GUIDANCE_SETTLED", json!({
                    "note_sha256":digest,"attempt":worker_attempt,"channel_id":credential.channel_id,
                    "session":session,"attempted":true,"delivered":answered,"turn_event":reply,
                    "stop_reason":recorded
                }))?;
            }
            Ok((confirmed, held, answered))
        })?)
        .await?;
        if answered {
            if let (Some(writer), Some(batch)) = (&self.early_writer, early) {
                writer.acknowledge(batch);
            }
        }
        self.worker_refused
            .store(held, std::sync::atomic::Ordering::SeqCst);
        // Keep the existing behavior for runtime turns other than execution workers.
        if refusal_is_degenerate {
            self.record_degenerate(&degenerate::Trip::refusal(), worker)
                .await?;
            return Err(CoreError::Refused("native_turn_degenerate"));
        }
        Ok(Turn {
            stop_reason: reason,
            updates,
            compacted,
            steering_confirmed,
        })
    }
    /// Open a writing worker's turn window: a start record naming the turn, then the
    /// checkout's dirty paths before the prompt is sent.
    async fn open_writer_turn(&self) -> CoreResult<WriterTurn> {
        let turn = crate::native_effects::identity()?[..24].to_owned();
        let c = self.credential.clone();
        let t = turn.clone();
        let checkout = self.policy.worktree_receipt();
        self.runtime_cancelled
            .store(false, std::sync::atomic::Ordering::SeqCst);
        if checkout.is_some() {
            self.policy
                .identity(true)
                .await
                .map_err(engine_error_to_core)?;
        }
        let started_checkout = checkout.clone();
        let since = receive(self.executor.publication(move |store| {
            store.record_writer_turn_start(&c, &t, started_checkout)
        })?)
        .await?;
        let before = crate::native_change_set::snapshot(self.policy.root.clone()).await;
        Ok(WriterTurn {
            turn,
            since,
            checkout,
            before,
        })
    }
    /// Observe deliverable changes around a writing turn. OpenCode and Codex
    /// can write through native tools. Claude uses callback-based attribution.
    /// A partial observation can diagnose changes without proving completeness.
    async fn settle_writer_turn(&self, window: Option<&WriterTurn>, ended: bool) -> CoreResult<()> {
        let Some(window) = window else {
            return Ok(());
        };
        let valid_checkout = window.checkout.is_none()
            || self.policy.identity(true).await.is_ok()
            || (ended
                && matches!(
                    self.policy.completed_prompt(self.session.id()).await,
                    Ok(true)
                ));
        let record = if valid_checkout {
            // A turn without a reply is only unknown while its engine can still write.
            // Once the engine process was observed to exit (before the listing below),
            // that listing is the turn's complete change set.
            // When the runtime itself cancelled the turn and the engine never answered,
            // the runtime ends the process now (the failed turn shuts its session down
            // next anyway) and waits for the exit, so its own interruption is not
            // reported as an unknown outcome.
            let cancelled = !ended
                && self
                    .runtime_cancelled
                    .load(std::sync::atomic::Ordering::SeqCst);
            if cancelled {
                self.engine.terminate();
            }
            let bound = if cancelled {
                RUNTIME_TERMINATION_WAIT
            } else {
                std::time::Duration::from_millis(50)
            };
            let engine_gone = !ended
                && tokio::time::timeout(bound, self.engine.exited())
                    .await
                    .is_ok();
            let after = crate::native_change_set::snapshot(self.policy.root.clone()).await;
            let mut observed = crate::native_change_set::record(&window.before, &after);
            crate::native_change_set::settle(
                &mut observed,
                if ended {
                    crate::native_change_set::TurnEnd::Replied
                } else if engine_gone {
                    crate::native_change_set::TurnEnd::EngineGone
                } else {
                    crate::native_change_set::TurnEnd::Unknown
                },
            );
            observed
        } else {
            crate::native_change_set::incomplete("worktree_binding_invalid")
        };
        let checkout = window.checkout.clone();
        let c = self.credential.clone();
        let (turn, since) = (window.turn.clone(), window.since);
        use cortex_engine::environment::EngineKind;
        let engine = self.engine_kind;
        receive(self.executor.write(move |db| {
            let task: String = db.query_row(
                "SELECT task_id FROM trusted_channels WHERE channel_id=?",
                [&c.channel_id],
                |r| r.get(0),
            )?;
            let native = match engine {
                EngineKind::OpenCode => true,
                EngineKind::Codex => true,
                EngineKind::Claude => db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND id>?
                     AND type IN ('NATIVE_PERMISSION_REQUESTED','NATIVE_PERMISSION_AUTO_ALLOWED')
                     AND json_extract(payload_json,'$.channel_id')=?
                     AND coalesce(json_extract(payload_json,'$.tool'),'') NOT LIKE 'mcp\\_\\_cortex\\_\\_%' ESCAPE '\\'
                     AND coalesce(json_extract(payload_json,'$.kind'),'') NOT IN ('read','search','fetch','think','switch_mode'))",
                    (&task, since, &c.channel_id),
                    |r| r.get::<_, bool>(0),
                )?,
            };
            let mut payload = json!({"channel_id":c.channel_id,"turn":turn,"native_mutation":native});
            if let Some(binding) = checkout { payload["checkout"] = binding; }
            crate::native_change_set::add(&mut payload, &record);
            lifecycle::event_tx(db, &task, "NATIVE_WRITER_TURN_CHANGES", payload)?;
            Ok(())
        })?)
        .await
    }
    async fn record_prompt_update(
        &self,
        params: Value,
        handoff: Option<i64>,
        reply_chunk: &mut Option<i64>,
        reply_turn: Option<&str>,
    ) -> CoreResult<bool> {
        if let Some(handoff) = handoff.filter(|_| reply_chunk.is_none()) {
            let update = &params["update"];
            if update["sessionUpdate"] == "agent_message_chunk"
                && update["content"]["type"] == "text"
                && update["content"]["text"]
                    .as_str()
                    .is_some_and(|text| !text.trim().is_empty())
            {
                *reply_chunk = crate::native_activity::record_steering_reply(
                    &self.executor,
                    &self.credential,
                    self.session.id(),
                    handoff,
                    &params,
                    reply_turn,
                )
                .await?;
                return Ok(false);
            }
        }
        self.record_update(params, reply_turn).await
    }

    /// Fence the exact expired channel before spending time on process cleanup.
    /// If settlement already committed before the deadline, keep that outcome;
    /// a delayed receipt wake cannot make a committed delivery unconfirmed.
    pub(super) async fn expire_steering(&self) -> CoreResult<bool> {
        let c = self.credential.clone();
        session_state_write(&self.executor, move |db| {
            let task: String = db.query_row("SELECT task_id FROM trusted_channels WHERE channel_id=?",
                [&c.channel_id], |r| r.get(0))?;
            let confirmed: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='STEERING_DELIVERED'
                    AND json_extract(payload_json,'$.channel_id')=?)", (&task, &c.channel_id), |r| r.get(0),
            )?;
            channels::revoke_tx(db, &c.channel_id)?;
            if !confirmed {
                lifecycle::event_tx(db, &task, "NATIVE_ACTIVE_STEER_EXPIRED", json!({"channel_id":c.channel_id}))?;
            }
            Ok(confirmed)
        }).await
    }

    async fn record_update(&self, params: Value, reply_turn: Option<&str>) -> CoreResult<bool> {
        if params["sessionId"] != self.session.id() {
            return Err(CoreError::Refused("native_activity_session_mismatch"));
        }
        let update = &params["update"];
        if let Some(found) = cortex_core::session_resume::occupancy_of(update) {
            if let Ok(mut latest) = self.occupancy.lock() {
                *latest = Some(found);
            }
            if let Ok(mut seen) = self.observed_context.lock() {
                *seen = Some(ObservedContext {
                    tokens: found.0,
                    window: (found.1 > 0).then_some(found.1),
                    basis: "reported",
                });
            }
        }
        let signal = matches!(
            update["sessionUpdate"].as_str(),
            Some("tool_call" | "tool_call_update")
        ) && (update["_meta"]["contextCompaction"].is_object()
            || self.engine_kind == cortex_engine::environment::EngineKind::Claude
                && update["_meta"]["claudeCode"]["toolName"] == "compact");
        if signal {
            let evidence = update["toolCallId"]
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= 512)
                .ok_or(CoreError::Refused("compaction_identity_missing"))?
                .to_owned();
            let phase = update["status"].as_str().unwrap_or("unknown").to_owned();
            let bound = self.credential.clone();
            let wire_session = self.session.id().to_owned();
            let retired = receive(self.executor.read_store(move |store| {
                store.native_session_retired(bound.display_task(), &bound.channel_id, &wire_session)
            })?)
            .await?;
            if retired {
                return Ok(false);
            }
            let c = self.credential.clone();
            let id = evidence.clone();
            let fresh = receive(self.executor.write(move|db|{
                let i=channels::authenticate(db,&c.channel_id,c.secret(),true)?;
                let session=format!("native:{}:{}",i.attempt,i.session.as_deref().unwrap());
                let seen:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM compaction_events_seen WHERE engine_session_ref=? AND evidence_id=? AND generation_id IS NOT NULL)",(&session,&evidence),|r|r.get(0))?;
                if phase!="completed" {
                    db.execute("INSERT OR IGNORE INTO compaction_events_seen VALUES (?,?,?,?,?,NULL)",(&session,&evidence,&i.task,&phase,cortex_core::now()))?;
                    return Ok(false);
                }
                cortex_core::recovery_context::generation_tx(db,&c,"observed_compaction",Some(&evidence))?;
                Ok(!seen)
            })?).await?;
            if fresh {
                // One divider in the Workspace conversation per completed compaction. It is
                // display history only: a failure to record it never fails the turn.
                let marker = json!({"sessionId":self.session.id(),"update":{
                    "sessionUpdate":"compaction_update","compactionId":id,"status":"completed"}});
                let _ = crate::native_activity::record(
                    &self.executor,
                    &self.credential,
                    self.session.id(),
                    self.engine_kind,
                    marker,
                )
                .await;
            }
            return Ok(fresh);
        }
        crate::native_activity::record_in_turn(
            &self.executor,
            &self.credential,
            self.session.id(),
            self.engine_kind,
            params,
            reply_turn,
        )
        .await?;
        Ok(false)
    }
    pub(crate) async fn compaction_continuation(
        &self,
        turn: &Turn,
    ) -> CoreResult<Option<&'static str>> {
        if !turn.compacted {
            return Ok(None);
        }
        let c = self.credential.clone();
        let needs_continuation = receive(self.executor.write(move |db| {
            let Ok(i) = channels::authenticate(db, &c.channel_id, c.secret(), true) else {
                return Ok(false);
            };
            let state = domain::task_tx(db, &i.task)?.0;
            Ok(if i.role == "coordinator" {
                matches!(state, TaskState::Planning | TaskState::Reconciling)
            } else {
                lifecycle::waits::current_tx(db, &i.task, i.assignment.as_deref().unwrap())?
                    .is_none()
            })
        })?)
        .await?;
        Ok(needs_continuation.then_some(
            "Continue from the rebuilt recovery capsule after observed compaction. Do not replay effects.",
        ))
    }

    /// Resolves when this session's engine process has exited.
    pub(crate) async fn process_exited(&self) {
        self.engine.exited().await
    }
    /// The engine process's retained, secret-free diagnostics (exit status or signal,
    /// transport close, bounded redacted stderr tail). The handle stays readable after
    /// [`Self::shutdown`], which completes them.
    pub(crate) fn diagnostics(&self) -> cortex_engine::engine::Diagnostics {
        self.engine.diagnostics()
    }
    /// This session's channel id.
    pub(crate) fn channel_id(&self) -> &str {
        &self.credential.channel_id
    }

    pub(super) async fn guidance_preemption(
        &self,
        message: Option<&Value>,
        coordinator_items: &[Value],
        observed: crate::native_owner_controls::GuidancePreemption,
        settled: bool,
    ) -> CoreResult<()> {
        let request = message
            .and_then(|m| m["requestId"].as_str())
            .map(str::to_owned);
        let replacement_ready = settled && !self.worker_refused();
        let items: Vec<_> = coordinator_items
            .iter()
            .map(|m| {
                json!({
                    "guidance_id":m["guidance_id"], "source_request":m["source_request"]
                })
            })
            .collect();
        let source = if request.is_some() {
            "owner"
        } else if !items.is_empty() {
            "coordinator"
        } else {
            return Ok(());
        };
        let channel = self.credential.channel_id.clone();
        let session = self.session.id().to_owned();
        session_state_write(&self.executor, move |db| {
            let (task, attempt): (String, String) = db.query_row(
                "SELECT task_id,attempt_id FROM trusted_channels WHERE channel_id=?", [&channel],
                |r| Ok((r.get(0)?, r.get(1)?)))?;
            lifecycle::event_tx(db, &task, "NATIVE_GUIDANCE_PREEMPTION", json!({
                "source":source, "replacement_ready":replacement_ready,
                "request":request, "coordinator_items":items, "attempt":attempt,
                "channel_id":channel, "session":session,
                "cancel_initiated":observed.cancel_initiated, "cancel_sent":observed.cancel_sent,
                "original_prompt":observed.original_prompt,
                "original_stop_reason":observed.original_stop_reason
            }))?;
            Ok(())
        }).await
    }

    pub(super) async fn guidance_delivery_result(
        &self,
        message: Option<&Value>,
        result: &CoreResult<Turn>,
        cancel_sent_for_replacement: bool,
    ) -> CoreResult<()> {
        let Some(message) = message else {
            return Ok(());
        };
        let request = message["requestId"].as_str().map(str::to_owned);
        let Some(request) = request else {
            return Ok(());
        };
        let reason = result
            .as_ref()
            .ok()
            .filter(|_| !self.worker_refused())
            .map(|turn| turn.stop_reason.as_str());
        // A cancelled reply confirms preemption, not delivery of the guidance in
        // that prompt. Only its own non-cancelled, non-refused reply can do that.
        let preempted = cancel_sent_for_replacement && reason == Some("cancelled");
        let delivered = reason.is_some_and(|r| !matches!(r, "cancelled" | "refusal"));
        let channel = self.credential.channel_id.clone();
        let session = self.session.id().to_owned();
        session_state_write(&self.executor, move |db| {
            let (task, attempt): (String, String) = db.query_row(
                "SELECT task_id,attempt_id FROM trusted_channels WHERE channel_id=?",
                [&channel],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            lifecycle::event_tx(
                db,
                &task,
                "NATIVE_GUIDANCE_SETTLED",
                json!({
                    "attempted":true,
                    "request":request, "attempt":attempt, "channel_id":channel,
                    "session":session, "delivered":delivered, "preempted":preempted
                }),
            )?;
            Ok(())
        })
        .await
    }
    /// Watch the durable attempt-bound queue. A wake is only an optimization;
    /// the initial read also catches instructions committed before this wait.
    pub(crate) async fn coordinator_guidance(&self, wait: bool) -> CoreResult<Vec<Value>> {
        loop {
            let wake = self.policy.guidance_changed.notified();
            tokio::pin!(wake);
            wake.as_mut().enable();
            let channel = self.credential.channel_id.clone();
            // A saturated reader queue is a transient admission failure of an observer
            // read: it must not end the worker prompt or question wait that owns it.
            let read = {
                let channel = channel.clone();
                self.executor.read(move |db| {
                let live: Option<(String, String)> = db.query_row(
                    "SELECT c.task_id,c.attempt_id FROM trusted_channels c
                     JOIN runtime_nodes n ON n.task_id=c.task_id AND n.assignment_ref=c.assignment_id
                     JOIN runtime_tasks t ON t.task_id=n.task_id AND t.revision=n.revision
                     WHERE c.channel_id=? AND c.revoked_at IS NULL AND t.state='EXECUTING'
                       AND n.stage='execution' AND n.status='running' AND n.result_json IS NULL",
                    [&channel], |r| Ok((r.get(0)?, r.get(1)?)),
                ).optional()?;
                match live {
                    Some((task, attempt)) => lifecycle::steering::pending_guidance(db, &task, &attempt),
                    None => Ok(Vec::new()),
                }
                })
            };
            let pending = match read {
                Ok(rx) => receive(rx).await?,
                Err(error) if error.code() == "busy" => {
                    #[cfg(test)]
                    self.policy.guidance_read_busy.notify_one();
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
                Err(error) => return Err(error),
            };
            if !wait || !pending.is_empty() {
                return Ok(pending);
            }
            #[cfg(test)]
            self.policy.guidance_read_idle.notify_one();
            wake.await;
        }
    }

    pub(crate) async fn forward_coordinator_guidance(
        &self,
        mut pending: Vec<Value>,
    ) -> CoreResult<()> {
        while !pending.is_empty() {
            let input: Vec<&str> = pending.iter().filter_map(|g| g["text"].as_str()).collect();
            let prompt = format!(
                "Coordinator guidance, oldest first (does not grant any authority or expand your assignment):\n{}",
                input.join("\n\n"),
            );
            match self.prompt_guidance(&prompt, &pending).await {
                // Publication or owner cancellation can fence the target just before
                // the replacement prompt. Never inject into a different attempt.
                Err(e) if e.code() == "channel_authority_refused" => return Ok(()),
                other => {
                    other?;
                }
            }
            pending = self.coordinator_guidance(false).await?;
        }
        Ok(())
    }

    pub(crate) fn prompt_active(&self) -> bool {
        self.session.prompt_active()
    }
    /// Count an ACP `refusal` stop as a degenerate turn, as the runtime's own turn loop
    /// does. Off by default, so a direct driver caller still sees the stop reason.
    pub(super) fn worker_refused(&self) -> bool {
        self.worker_refused
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(crate) fn treat_refusal_as_degenerate(&self) {
        self.refusal_is_degenerate
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
    /// Durable record of a degenerate turn: the rule, the engine message id and the
    /// message size, never its text. A worker's record names its node and plan
    /// revision, which bound the runtime's single retry of that node.
    async fn record_degenerate(&self, trip: &degenerate::Trip, worker: bool) -> CoreResult<()> {
        self.record_turn_limit(trip, worker, "NATIVE_TURN_DEGENERATE")
            .await
    }

    async fn review_read_progress(&self) -> CoreResult<Option<(i64, i64, u64)>> {
        let c = self.credential.clone();
        session_store_read(&self.executor, false, move |store| {
            store.read(|db| crate::native_project::review_read_progress(db, &c))
        })
        .await
    }

    async fn record_turn_limit(
        &self,
        trip: &degenerate::Trip,
        worker: bool,
        event: &'static str,
    ) -> CoreResult<()> {
        let channel = self.credential.channel_id.clone();
        let session = self.session.id().to_owned();
        let trip = trip.clone();
        receive(self.executor.write(move |db| {
            let (task, assignment): (String, Option<String>) = db.query_row(
                "SELECT task_id,assignment_id FROM trusted_channels WHERE channel_id=?",
                [&channel],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let node: Option<(String, i64)> = match &assignment {
                Some(a) => db
                    .query_row(
                        "SELECT node_id,revision FROM runtime_nodes WHERE task_id=? AND assignment_ref=?",
                        (&task, a),
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?,
                None => None,
            };
            lifecycle::event_tx(
                db,
                &task,
                event,
                json!({"channel_id":channel,"session":session,
                    "role":if worker {"worker"} else {"coordinator"},
                    "assignment_ref":assignment,"node":node.as_ref().map(|n|&n.0),"revision":node.as_ref().map(|n|n.1),
                    "rule":trip.rule,"message_id":trip.message_id,"chars":trip.chars,
                    "repeated_share":trip.repeated_share,"tool":trip.tool,"count":trip.count}),
            )?;
            Ok(())
        })?)
        .await
    }
    pub(crate) async fn coordinator_plan_handed_off(&self) -> CoreResult<bool> {
        if !self.policy.ordinary_coordinator {
            return Ok(false);
        }
        let task = self.credential.display_task().to_owned();
        let channel = self.credential.channel_id.clone();
        session_state_write(&self.executor, move |db| {
            lifecycle::plan::coordinator_handed_off(db, &task, &channel)
        })
        .await
    }

    /// Record the turn's single chat-language correction request when this coordinator
    /// channel is still live (not revoked, stopped or superseded). Only sizes are kept,
    /// never the withheld text.
    async fn request_language_correction(
        &self,
        language: &'static str,
        withheld: usize,
    ) -> CoreResult<bool> {
        let c = self.credential.clone();
        receive(self.executor.write(move |db| {
            let Ok(identity) = channels::authenticate(db, &c.channel_id, c.secret(), true) else {
                return Ok(false);
            };
            lifecycle::event_tx(
                db,
                &identity.task,
                "NATIVE_CHAT_LANGUAGE_CORRECTION",
                json!({"channel_id":c.channel_id,"language":language,"withheld_bytes":withheld}),
            )?;
            Ok(true)
        })?)
        .await
    }
    /// Check whether this worker channel was revoked or its owner epoch replaced.
    async fn authority_revoked(&self) -> bool {
        let channel = self.credential.channel_id.clone();
        let task = self.credential.display_task().to_owned();
        let Ok(reply) = self.executor.read_store(move |store| {
            store.worker_authority_revoked(&task, &channel)
        }) else {
            return false;
        };
        receive(reply).await.unwrap_or(false)
    }
    pub async fn cancel(&self) -> CoreResult<()> {
        self.runtime_cancelled
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.policy.shown_phase.cancel();
        self.engine
            .cancel(&self.session)
            .await
            .map_err(|_| CoreError::Refused("native_cancel_outcome_unknown"))
    }
    /// Resume the same session with its terminal receipts after a pending command reply
    /// or premature submission. The supervisor owns the command deadline.
    pub(crate) async fn command_continuation(
        &self,
        after: i64,
        include_regular: bool,
    ) -> CoreResult<Option<(i64, String)>> {
        let channel = self.credential.channel_id.clone();
        let pending = session_state_read(&self.executor, true, move |db| {
            // A successful result or a revoked channel already closed this assignment.
            let mut events = db.prepare(
                "SELECT e.id,e.type,e.payload_json,c.task_id FROM trusted_channels c
                 LEFT JOIN runtime_nodes n ON n.task_id=c.task_id AND n.assignment_ref=c.assignment_id
                 JOIN runtime_events e ON e.task_id=c.task_id
                 WHERE c.channel_id=? AND c.revoked_at IS NULL
                   AND ((c.role='worker' AND n.status='running' AND n.result_json IS NULL)
                     OR (c.role='coordinator' AND c.assignment_id IS NULL AND e.type='NATIVE_OUTSIDE_REPLY_DEFERRED'
                       AND EXISTS(SELECT 1 FROM task_owners o WHERE o.task_id=c.task_id AND o.epoch=c.owner_epoch)))
                   AND e.id>? AND (e.type='NATIVE_OUTSIDE_REPLY_DEFERRED'
                     OR (? AND e.type IN ('NATIVE_COMMAND_PENDING_REPLY','WORKER_RESULT_REFUSED')))
                   AND json_extract(e.payload_json,'$.channel_id')=c.channel_id
                   AND json_extract(e.payload_json,'$.attempt')=c.attempt_id ORDER BY e.id")?;
            let mut rows = events.query((&channel, after, include_regular))?;
            let mut cursor = after;
            let mut task = None;
            let mut refs = std::collections::BTreeSet::new();
            let mut deferred = std::collections::BTreeSet::new();
            let mut refusal_code: Option<(String, Vec<String>)> = None;
            while let Some(row) = rows.next()? {
                cursor = row.get(0)?;
                task = Some(row.get::<_, String>(3)?);
                let kind: String = row.get(1)?;
                let detail: Value = serde_json::from_str(&row.get::<_, String>(2)?)?;
                if kind == "NATIVE_COMMAND_PENDING_REPLY" {
                    refs.insert(detail["ref"].as_str().ok_or(CoreError::Refused("invalid_command_handle"))?.to_owned());
                } else if kind == "NATIVE_OUTSIDE_REPLY_DEFERRED" {
                    deferred.insert((waits_ref(&detail, "attempt")?.to_owned(), waits_ref(&detail, "request_key")?.to_owned()));
                } else if detail["code"] == "command_not_settled" {
                    refs.extend(serde_json::from_value::<Vec<String>>(detail["command_refs"].clone())?);
                } else {
                    refusal_code = detail["code"].as_str().map(|code| {
                        let missing = serde_json::from_value::<Vec<String>>(detail["missing"].clone())
                            .unwrap_or_default();
                        (code.to_owned(), missing)
                    });
                }
            }
            drop(rows);
            if let Some(task) = &task {
                for wait in waits::projection_tx(db, task)? {
                    if wait["kind"] == "command" && wait["channel_id"] == channel {
                        if let Some(reference) = wait["tool_call_ref"].as_str() {
                            refs.remove(reference);
                        }
                    }
                }
            }
            // The turn ended with this assignment still open on this channel and no
            // result: the worker has not finished, so the same session is asked to.
            let open: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM trusted_channels c
                 JOIN runtime_nodes n ON n.task_id=c.task_id AND n.assignment_ref=c.assignment_id
                 WHERE c.channel_id=? AND c.revoked_at IS NULL AND n.status='running' AND n.result_json IS NULL)",
                [&channel], |r| r.get(0),
            )?;
            let latest: i64 = db.query_row("SELECT coalesce(max(id),0) FROM runtime_events", [], |r| r.get(0))?;
            Ok((cursor, refs, deferred, task, refusal_code, open, latest))
        }).await?;
        let (id, mut refs, deferred, task, refusal_code, open, latest) = pending;
        let Some(task) = task else {
            return Ok((open && include_regular).then(|| (latest, String::from(
                "Your turn ended, but this assignment has no recorded result yet. Finish it in this session: complete every part you can within your role and permissions, then submit the complete result. Report a part as not done only for a genuine dead end, with its blocker as the result_submit schema describes."
            ))));
        };
        for reference in &refs {
            let done = self
                .policy
                .commands
                .lock()
                .await
                .get(reference)
                .filter(|command| command.task == task)
                .map(|command| command.done.clone());
            if let Some(mut done) = done {
                let _ = done.wait_for(|settled| *settled).await;
            }
        }
        let correction = refusal_code.map(|(code, missing)| {
            let mut message = format!(
                "Your result submission was refused with `{code}`. Correct the reported issue, rerun any failed check exactly, and submit the complete result again. Do not claim success from an incomplete or missing check."
            );
            if !missing.is_empty() {
                message.push_str(&format!(
                    " Still outstanding, to finish in this session: {}.",
                    missing.join("; ")
                ));
            }
            message
        });
        let mut messages = Vec::new();
        let outside_channel = self.credential.channel_id.clone();
        for (attempt, key) in deferred {
            let (task, channel) = (task.clone(), outside_channel.clone());
            let read = move |db: &rusqlite::Connection| {
                crate::native_access::deferred_outside_receipt(db, &task, &channel, &attempt, &key)
            };
            loop {
                match session_state_read(&self.executor, true, read.clone()).await {
                    Ok(Some(receipt)) => {
                        if let Some(reference) = receipt["tool_call_ref"].as_str() {
                            refs.remove(reference);
                        }
                        messages.push(format!("A host command you requested has settled. Use this original receipt: {receipt}"));
                        break;
                    }
                    Ok(None) => {}
                    Err(CoreError::Refused("outside_reply_binding_lost")) => break,
                    Err(error) => return Err(error),
                }
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        }
        if refs.is_empty() {
            messages.extend(correction);
            return Ok((!messages.is_empty()).then(|| (id, messages.join("\n"))));
        }
        let channel = self.credential.channel_id.clone();
        let receipts = receive(self.executor.read(move |db| {
            let mut receipts = Vec::new();
            for reference in refs {
                let receipt: Option<String> = db.query_row(
                    "SELECT json_object('ref',?, 'exit_code',json_extract(result_json,'$.exit_code'),
                    'failure',json_extract(result_json,'$.failure'),
                    'outcome',json_extract(result_json,'$.outcome'),
                    'launched',result_json -> '$.launched',
                    'cause',json_extract(result_json,'$.cause'),
                    'message',json_extract(result_json,'$.message'),
                    'retry_request_key',json_extract(result_json,'$.retry_request_key')) FROM runtime_requests
                    WHERE task_id=? AND actor=? AND operation='command_run' AND json_extract(result_json,'$.tool_call_ref')=?
                    AND json_extract(result_json,'$.settled')=1",
                    (&reference, &task, &channel, &reference),
                    |r| r.get(0),
                )
                .optional()?;
                let Some(raw) = receipt else {
                    return Err(CoreError::Refused("lost_worker_action_outcome_unknown"));
                };
                receipts.push(serde_json::from_str::<Value>(&raw)?);
            }
            Ok(receipts)
        })?)
        .await?;
        let mut message = format!(
            "Commands launched during your turn have now settled. Their final receipts: {}. Inspect their output with command_status and submit the result with the observed outcomes.",
            json!(receipts)
        );
        for addition in messages.into_iter().chain(correction) {
            message.push('\n');
            message.push_str(&addition);
        }
        Ok(Some((id, message)))
    }
    /// Return the event cursor immediately before a worker prompt starts. A
    /// continuation must only consume a refusal produced by that prompt, never
    /// one retained from an earlier turn on the same channel.
    pub(crate) async fn event_cursor(&self) -> CoreResult<i64> {
        receive(
            self.executor
                .read_store(cortex_core::Store::runtime_event_cursor)?,
        )
        .await
    }
    pub(crate) async fn wait_state(&self) -> CoreResult<SessionWait> {
        let reservation = self.reservation.clone();
        let c = self.credential.clone();
        let session = self.session.id().to_owned();
        let (state, pending) = receive(self.executor.write(move |db| {
            let (task, assignment, coordinator): (String, String, bool) = db.query_row(
                "SELECT task_id,idempotency_key,role_id='orchestrator' FROM delegation_provisioning WHERE channel_id=?",
                [&c.channel_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            if coordinator {
                if lifecycle::plan::coordinator_handed_off(db, &task, &c.channel_id)? {
                    return Ok((SessionWait::CoordinatorPlanHandedOff, None));
                }
                let state = lifecycle::skill_proposals::continuation(db, &task, &c.channel_id, false)?;
                return Ok((match state.as_deref() {
                    Some("ready") => SessionWait::Ready,
                    Some("open") => SessionWait::Open(None),
                    _ => SessionWait::None,
                }, None));
            }
            waits::dependency::refresh_live(db, &task, &assignment)?;
            let Some(mut wait) = waits::current_tx(db, &task, &assignment)? else {
                let signal = waits::dependency::live_waiting(db, &task, &assignment)?
                    .filter(|wait| wait["channel_id"] == c.channel_id && wait["engine_session_ref"] == session);
                return Ok((signal.map_or(SessionWait::None, SessionWait::DependencyPending), None));
            };
            if wait["channel_id"] != c.channel_id || wait["engine_session_ref"] != session {
                return Ok((SessionWait::None, None));
            }
            if wait["kind"] == "dependency" && wait["status"] == "checkpoint" {
                return Ok((SessionWait::DependencyCheckpoint, None));
            }
            if wait["kind"] == "external_job" && wait["status"] == "open" {
                if wait["watch"] == true {
                    return Ok((SessionWait::ExternalJobWatch, None));
                }
                return Ok((SessionWait::None, Some(wait)));
            }
            if wait["question_id"].is_string() && wait["status"] == "open" {
                if waits::retire_question_writer_tx(db, &mut wait, &reservation)? {
                    return Ok((SessionWait::QuestionWriterRetiring, None));
                }
                return Ok((SessionWait::Open(Some(Duration::from_secs(1))), None));
            }
            waits::refresh_command_tx(db, &mut wait, false)?;
            let retry = scheduler::policy::poll_access_tx(db, &mut wait, &cortex_core::now())?;
            let command = if wait["kind"] == "command" && wait["status"] == "open" {
                Some(wait.clone())
            } else { None };
            Ok((match wait["status"].as_str() {
                Some("open") => SessionWait::Open(retry),
                Some("ready") => SessionWait::Ready,
                _ => SessionWait::None,
            }, command))
        })?).await?;
        let Some(pending) = pending else {
            return Ok(state);
        };
        if pending["kind"] == "external_job" {
            return self.observe_external_job(&pending).await;
        }
        let (task, assignment, reference) = (
            waits_ref(&pending, "task_id")?.to_owned(),
            waits_ref(&pending, "assignment_ref")?.to_owned(),
            waits_ref(&pending, "tool_call_ref")?.to_owned(),
        );
        let monitor = self
            .policy
            .commands
            .lock()
            .await
            .get(&reference)
            .filter(|command| command.task == task)
            .map(|command| command.done.clone());
        if let Some(done) = monitor.filter(|done| !*done.borrow()) {
            return Ok(SessionWait::Command(done));
        }
        // A monitor can end before importing the supervisor's durable status.
        // Try the bound status before making the continuation outcome unknown.
        let channel = waits_ref(&pending, "channel_id")?.to_owned();
        receive(self.executor.publication(move |store| {
            let _ =
                crate::native_command_handles::import_finished(store, &task, &channel, &reference);
            store.write(|db| {
                let Some(mut wait) = waits::current_tx(db, &task, &assignment)? else {
                    return Ok(SessionWait::None);
                };
                if wait["kind"] != "command"
                    || wait["tool_call_ref"] != reference
                    || wait["channel_id"] != channel
                {
                    return Ok(SessionWait::None);
                }
                waits::refresh_command_tx(db, &mut wait, true)?;
                Ok(match wait["status"].as_str() {
                    Some("ready") => SessionWait::Ready,
                    Some("open") => SessionWait::Open(None),
                    _ => SessionWait::None,
                })
            })
        })?)
        .await
    }
    async fn observe_external_job(&self, wait: &Value) -> CoreResult<SessionWait> {
        use crate::external_job_artifact::{self, Observation};
        fn clock_ms() -> i64 {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
                .try_into()
                .unwrap_or(i64::MAX)
        }
        fn timestamp(wait: &Value, name: &str) -> CoreResult<i64> {
            wait[name]
                .as_i64()
                .ok_or(CoreError::Refused("invalid_worker_wait"))
        }
        if wait["continuation_required"] == true {
            return Ok(SessionWait::None);
        }
        let now = clock_ms();
        let deadline = timestamp(wait, "deadline_ms")?;
        let next = timestamp(wait, "next_probe_ms")?.min(deadline);
        if now < next {
            return Ok(SessionWait::ExternalJob(Duration::from_millis(
                (next - now) as u64,
            )));
        }
        let identity = self
            .policy
            .identity(true)
            .await
            .map_err(|error| match error {
                Error::Refused(code) => CoreError::Refused(code),
                _ => CoreError::Refused("external_job_authority_unavailable"),
            })?;
        if wait["task_id"] != identity.task
            || wait["attempt_id"] != identity.attempt
            || wait["assignment_ref"].as_str() != identity.assignment.as_deref()
        {
            return Ok(SessionWait::None);
        }
        let root = self.policy.root.clone();
        let now = clock_ms();
        // A renewing wait probes at its window's end too: the runtime renews the window
        // while the job reads as running (`waits::observe_external_job_tx`). Only the
        // overall deadline ends the observation without a probe.
        let overall = wait["overall_deadline_ms"].as_i64().unwrap_or(deadline);
        let (state, reason) = if now >= deadline.max(overall) {
            ("deadline", Some("external_job_deadline"))
        } else {
            let path = wait["job"]["path"]
                .as_str()
                .ok_or(CoreError::Refused("invalid_worker_wait"))?
                .to_owned();
            let run = waits_ref(&wait["job"], "run_id")?.to_owned();
            let probe_root = root.clone();
            let observation = tokio::time::timeout(
                Duration::from_millis((deadline.max(overall) - now).clamp(1, 3_000) as u64),
                tokio::task::spawn_blocking(move || {
                    external_job_artifact::observe(&probe_root, &path, &run)
                }),
            )
            .await;
            match observation {
                Ok(Ok(Observation::Pending(reason))) => ("pending", Some(reason)),
                Ok(Ok(Observation::Running)) => ("running", None),
                Ok(Ok(Observation::Success)) => ("success", None),
                Ok(Ok(Observation::Failure)) => ("failure", None),
                Ok(Ok(Observation::Error(reason))) => ("error", Some(reason)),
                _ => ("error", Some("external_job_probe_unavailable")),
            }
        };
        let probe_version = waits::external_job_probe_version(wait)?;
        let wait_id = waits_ref(wait, "wait_id")?.to_owned();
        let assignment = identity
            .assignment
            .clone()
            .ok_or(CoreError::Refused("worker_required"))?;
        let c = self.credential.clone();
        let observed = receive(self.executor.write(move |db| {
            let current = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
            if current != identity || crate::native_project::identity_root(db, &current)? != root {
                return Err(CoreError::Refused("channel_identity_changed"));
            }
            waits::observe_external_job_tx(
                db,
                &current.task,
                &assignment,
                &wait_id,
                probe_version,
                state,
                reason,
            )
        })?)
        .await?;
        let Some(observed) = observed else {
            return Ok(SessionWait::ExternalJob(Duration::from_millis(200)));
        };
        if observed["status"] == "ready" {
            return Ok(SessionWait::Ready);
        }
        let next = timestamp(&observed, "next_probe_ms")?.min(deadline);
        Ok(SessionWait::ExternalJob(Duration::from_millis(
            next.saturating_sub(clock_ms()).max(0) as u64,
        )))
    }
    /// Deliver the ready wait and settle its exact receipt before the runtime
    /// applies ordinary post-turn handling to any observed ACP reply.
    pub async fn deliver_wait(&self) -> CoreResult<Option<SettledWaitDelivery>> {
        self.deliver_wait_with_shutdown(None).await
    }

    pub(crate) async fn deliver_wait_with_shutdown(
        &self,
        shutdown: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> CoreResult<Option<SettledWaitDelivery>> {
        enum Claim {
            Coordinator(String),
            Worker(Value, i64),
        }

        let c = self.credential.clone();
        let session = self.session.id().to_owned();
        let claimed = receive(self.executor.write(move |db| {
            // A submitted writer job can still run after its awaiting turn is
            // dropped. Order the claim itself against the shutdown signal,
            // holding the watch read guard until this synchronous claim ends.
            let stopping = shutdown.as_ref().map(|stop| stop.borrow());
            if stopping.as_ref().is_some_and(|stop| **stop) {
                return Ok(None);
            }
            let i = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
            if i.role == "coordinator" {
                return lifecycle::skill_proposals::continuation(db, &i.task, &c.channel_id, true)
                    .map(|next| next.map(Claim::Coordinator));
            }
            let assignment = i.assignment.ok_or(CoreError::Refused("worker_required"))?;
            // Requests after this watermark can only be from the delivery's own turn.
            let before: i64 = db.query_row(
                "SELECT coalesce(max(rowid),0) FROM runtime_requests WHERE task_id=? AND actor=?",
                (&i.task, &c.channel_id),
                |r| r.get(0),
            )?;
            Ok(waits::claim_tx(db, &i.task, &assignment, &session)?
                .map(|d| Claim::Worker(d, before)))
        })?)
        .await?;
        let (delivery, before) = match claimed {
            None => return Ok(None),
            Some(Claim::Coordinator(text)) => {
                let turn = self.prompt(&text).await?;
                return Ok(Some(SettledWaitDelivery { turn: Some(turn) }));
            }
            Some(Claim::Worker(delivery, before)) => (delivery, before),
        };
        let text = delivery["answer"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| delivery["answer"].to_string());
        let result = self.prompt(&text).await;
        let c = self.credential.clone();
        // A limit reply on this exact prompt can settle delivery when the adapter
        // also reported completed compaction during that turn.
        let delivered = result.as_ref().is_ok_and(|turn| {
            turn.stop_reason == "end_turn"
                || turn.compacted
                    && matches!(
                        turn.stop_reason.as_str(),
                        "max_tokens" | "max_turn_requests"
                    )
        });
        let settled = receive(self.executor.write(move |db| {
            let task: String = db.query_row(
                "SELECT task_id FROM trusted_channels WHERE channel_id=?",
                [&c.channel_id],
                |r| r.get(0),
            )?;
            // A channel may be revoked by result_submit before ACP replies. Only
            // this attempt's durable result after this claimed delivery proves it
            // consumed the answer; transport loss by itself remains unknown.
            let recorded = db.query_row("SELECT EXISTS(SELECT 1 FROM runtime_requests r
                JOIN trusted_channels c ON c.channel_id=r.actor AND c.task_id=r.task_id
                JOIN task_owners o ON o.task_id=c.task_id AND o.epoch=c.owner_epoch
                JOIN runtime_events e ON e.task_id=c.task_id AND e.type IN ('WORKER_COMPLETED','WORKER_FAILED')
                AND json_extract(e.payload_json,'$.attempt_id')=c.attempt_id
                WHERE r.task_id=? AND r.actor=? AND r.operation='result_submit'
                AND e.id>(SELECT max(id) FROM runtime_events WHERE task_id=r.task_id AND type='WORKER_CONTINUATION_STARTED'
                AND json_extract(payload_json,'$.delivery_id')=?))",
                    (&task,&c.channel_id,delivery["wait"]["delivery_id"].as_str()), |r|r.get::<_,bool>(0))?;
            // The engine acted in the answer's turn (a tool call through this channel
            // after the answer was sent): it received the answer, even when that call
            // (a replan request, a stop) ended the turn before ACP replied.
            let acted: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_requests WHERE task_id=? AND actor=? AND rowid>?)",
                (&task, &c.channel_id, before),
                |r| r.get(0),
            )?;
            let current = channels::authenticate(db, &c.channel_id, c.secret(), true).is_ok();
            let failure = if delivered && current || recorded || acted {
                None
            } else {
                Some("answer_delivery_unknown")
            };
            let (wait_id, delivery_id) = (
                delivery["wait"]["wait_id"].as_str().unwrap(),
                delivery["wait"]["delivery_id"].as_str().unwrap(),
            );
            let finished = waits::finish_tx(db, &task, wait_id, delivery_id, failure)?;
            // A call made in the answer's own turn can end the assignment before ACP
            // replies: a replan request cancels it, and the cancellation closes this
            // delivery's wait as `cancelled`. With the answer proven received, the
            // runtime's own close is that delivery's outcome, never an unconfirmed one.
            let closed = !finished
                && failure.is_none()
                && waits::projection_tx(db, &task)?.iter().any(|w| {
                    w["wait_id"] == wait_id
                        && w["delivery_id"] == delivery_id
                        && w["status"] == "cancelled"
                });
            Ok((finished || closed) && failure.is_none())
        })?)
        .await?;
        // A degenerate answer turn is retried like any other degenerate turn.
        if let Err(error) = &result {
            if error.code() == "native_turn_degenerate" {
                return Err(CoreError::Refused("native_turn_degenerate"));
            }
        }
        if !settled {
            return Err(CoreError::Refused("native_answer_delivery_unconfirmed"));
        }
        Ok(Some(SettledWaitDelivery { turn: result.ok() }))
    }
    pub async fn shutdown(self) -> CoreResult<()> {
        self.shutdown_managed(None).await.map(|_| ())
    }

    /// Retire a controlled worker when its owning service is shutting down.
    pub async fn shutdown_worker_for_service_stop(
        self,
        service: tokio::sync::watch::Receiver<bool>,
    ) -> CoreResult<()> {
        let identity = self
            .policy
            .identity(true)
            .await
            .map_err(engine_error_to_core)?;
        if identity.role != "worker" || identity.assignment.is_none() || !*service.borrow() {
            return Err(CoreError::Refused("native_service_stop_not_confirmed"));
        }
        let mut ending = WorkerTurnEnding {
            cause: "native_service_stopped",
            prompt_failure: None,
            service,
        };
        self.shutdown_worker(None, &mut ending).await.map(|_| ())
    }

    pub(super) async fn shutdown_managed(
        self,
        attempt: Option<&mut crate::native_route_hold::Attempt>,
    ) -> CoreResult<cortex_engine::engine::DiagnosticSnapshot> {
        self.shutdown_owned(attempt, None, None).await
    }

    pub(super) async fn shutdown_worker(
        self,
        attempt: Option<&mut crate::native_route_hold::Attempt>,
        ending: &mut WorkerTurnEnding,
    ) -> CoreResult<cortex_engine::engine::DiagnosticSnapshot> {
        self.shutdown_owned(attempt, None, Some(ending)).await
    }

    /// Retire the target of an unconfirmed guidance preemption. Its command
    /// supervisor and teardown must settle before the assignment can retry.
    pub(super) async fn shutdown_after_guidance_loss(
        self,
        service: tokio::sync::watch::Receiver<bool>,
        batch: tokio::sync::watch::Receiver<bool>,
    ) -> CoreResult<cortex_engine::engine::DiagnosticSnapshot> {
        self.shutdown_owned(None, Some((service, batch)), None)
            .await
    }

    async fn shutdown_owned(
        self,
        attempt: Option<&mut crate::native_route_hold::Attempt>,
        guidance_loss: Option<(
            tokio::sync::watch::Receiver<bool>,
            tokio::sync::watch::Receiver<bool>,
        )>,
        worker: Option<&mut WorkerTurnEnding>,
    ) -> CoreResult<cortex_engine::engine::DiagnosticSnapshot> {
        let refusal = attempt.as_ref().and_then(|_| self.provider_refusal());
        #[cfg(test)]
        let wait_for_monitor = self.wait_for_shutdown_monitor;
        let Self {
            executor,
            capacity_changed,
            credential,
            reservation,
            engine,
            broker,
            external,
            policy,
            ..
        } = self;
        let ch = credential.channel_id.clone();
        // Fence the retiring channel and check for a committed stop in one
        // transaction. This closes the race with a naturally ending worker.
        let guidance_loss_requested = guidance_loss.is_some();
        let question_retirement = worker
            .as_ref()
            .is_some_and(|ending| ending.cause == "question_writer_retiring");
        let retiring = credential.clone();
        let before_fence = engine.diagnostics();
        let stop = session_state_write(&executor, move |db| {
            let target: Option<(String, String)> = db.query_row(
                "SELECT c.task_id,c.role FROM trusted_channels c WHERE c.channel_id=?",
                [&ch], |r| Ok((r.get(0)?, r.get(1)?)),
            ).optional()?;
            let Some((task, role)) = target else {
                return if guidance_loss_requested {
                    Err(CoreError::Refused("native_shutdown_unconfirmed"))
                } else {
                    Ok(((None, false), false))
                };
            };
            if role != "worker" { return Ok(((None, false), false)); }
            let live = channels::authenticate(db, &ch, retiring.secret(), false).is_ok()
                && before_fence.snapshot().transport_close.is_none();
            channels::revoke_tx(db, &ch)?;
            let requested: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='WORKER_STOPPED_BY_COORDINATOR'
                 AND json_extract(payload_json,'$.worker_channel')=?)", (&task, &ch), |r| r.get(0),
            )?;
            let checkpoint: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_requests WHERE task_id=? AND actor=?
                 AND operation IN (?,'scope_request','replan_request','escalation_request')
                 AND json_extract(result_json,'$.status')='checkpoint_requested')",
                (&task, &ch, waits::dependency::CHECKPOINT), |r| r.get(0),
            )?;
            Ok((((requested || guidance_loss_requested || question_retirement).then_some(task), checkpoint), live))
        }).await;
        let fenced_live_worker = matches!(&stop, Ok((_, true)));
        let stop = stop.map(|(stop, _)| stop);
        // Let running calls record terminal receipts before closing their broker.
        if matches!(&stop, Ok((Some(_), _))) {
            stop_channel_commands(&policy.commands, &credential.channel_id).await;
        }
        let diagnostics = engine.diagnostics();
        #[cfg(test)]
        if wait_for_monitor {
            tokio::time::timeout(RUNTIME_TERMINATION_WAIT, engine.exited())
                .await
                .expect("the authority monitor should observe the revoked channel");
        }
        let mut observation = if engine.shutdown().await.is_ok() {
            ProcessObservation::ConfirmedExited
        } else {
            ProcessObservation::Unknown
        };
        let broker_result = broker.shutdown().await;
        let mut external_ok = true;
        for a in external {
            external_ok &= a.shutdown().await.is_ok();
        }
        let strict_settlement = matches!(&stop, Ok((Some(_), _) | (_, true)));
        let commands_settled = match stop {
            Ok((Some(task), _)) => {
                let channel = credential.channel_id.clone();
                // There may have been a command preparing as the fence committed.
                // Its own authority check prevents late starts; check its receipt too.
                stop_channel_commands(&policy.commands, &channel).await;
                matches!(
                    session_state_read(&executor, true, move |db| {
                        domain::coordinator_stop_commands_settled(db, &task, &channel)
                    })
                    .await,
                    Ok(true)
                )
            }
            Ok((None, _)) => true,
            Err(_) => false,
        };
        if !external_ok || !commands_settled || (strict_settlement && broker_result.is_err()) {
            observation = ProcessObservation::Unknown;
        }
        let provider_limit = refusal.and_then(|(limit, activity)| {
            (observation == ProcessObservation::ConfirmedExited
                && broker_result.is_ok()
                && !activity.load(std::sync::atomic::Ordering::SeqCst))
            .then_some(limit)
        });
        if let (Some(attempt), Some(limit)) = (attempt, provider_limit) {
            attempt.limited(limit, credential.channel_id.clone());
        }
        // The authority monitor can close ACP after our revoke commits but
        // before Engine::shutdown runs. Only attribute that race to a confirmed
        // host fence. Keep the engine's first observation intact.
        let mut snapshot = diagnostics.snapshot();
        if fenced_live_worker && snapshot.transport_close == Some("authority_refused") {
            snapshot.transport_close = Some("host_shutdown");
        }
        // A bound engine scope can exit before the service's stop watch
        // fires. Resolve that cause while this attempt still owns capacity.
        let ending = if let Some(ending) = worker {
            use crate::native_runtime::{service_stop_cause, Runtime};
            if ending.cause != "native_service_stopped"
                && service_stop_cause(ending.cause, true) == "native_service_stopped"
                && Runtime::observed_service_stop(&mut ending.service, snapshot.exit.as_deref())
                    .await
            {
                ending.cause = "native_service_stopped";
            }
            (observation == ProcessObservation::ConfirmedExited && provider_limit.is_none()).then(
                || AttemptEnding::Worker {
                    cause: ending.cause,
                    prompt_failure: ending.prompt_failure,
                    diagnostics: snapshot.clone(),
                },
            )
        } else if observation == ProcessObservation::ConfirmedExited {
            guidance_loss.map(|(service, batch)| AttemptEnding::UnconfirmedGuidance {
                diagnostics: snapshot.clone(),
                service,
                batch,
            })
        } else {
            None
        };
        settle(
            &executor,
            credential,
            reservation,
            observation,
            provider_limit,
            ending,
        )
        .await?;
        if observation == ProcessObservation::ConfirmedExited {
            capacity_changed.notify_waiters();
        }
        if observation != ProcessObservation::ConfirmedExited
            || broker_result.is_err()
            || !external_ok
        {
            return Err(CoreError::Refused("native_shutdown_unconfirmed"));
        }
        Ok(snapshot)
    }
}

/// Only buffer a possible standalone acknowledgement after a tool published
/// an owner question on this turn. As soon as any substantive text arrives,
/// release the entire original message in its original chunks.
#[derive(Default)]
struct QuestionNarration {
    identity: Option<(Value, Value)>,
    held: Vec<Value>,
    text: String,
    passthrough: bool,
}

impl QuestionNarration {
    fn push(&mut self, params: Value, published: bool) -> Vec<Value> {
        let update = &params["update"];
        let is_text =
            update["sessionUpdate"] == "agent_message_chunk" && update["content"]["type"] == "text";
        if !is_text {
            // Interleaving does not prove that the engine ended the message.
            // Preserve a candidate before publishing any other visible event.
            self.passthrough |= !self.held.is_empty();
            let mut visible = std::mem::take(&mut self.held);
            visible.push(params);
            return visible;
        }
        let identity = (params["sessionId"].clone(), update["messageId"].clone());
        let mut visible = Vec::new();
        if self.identity.as_ref() != Some(&identity) {
            visible = self.finish();
            self.identity = Some(identity);
        }
        if !published || self.passthrough {
            self.passthrough = true;
            visible.push(params);
            return visible;
        }
        let text = update["content"]["text"].as_str().unwrap_or_default();
        if self.held.len() < 128 && self.text.len() + text.len() <= 256 {
            self.text.push_str(text);
            if cortex_core::question_narration::possible_acknowledgement(&self.text) {
                self.held.push(params);
                return visible;
            }
        }
        self.passthrough = true;
        visible.append(&mut self.held);
        visible.push(params);
        visible
    }

    fn finish(&mut self) -> Vec<Value> {
        let next = std::mem::take(self);
        if cortex_core::question_narration::is_acknowledgement(&next.text) {
            Vec::new()
        } else {
            next.held
        }
    }
}

/// A coordinator whose tool call was refused corrects it and calls again; the
/// owner's chat shows no recovery narration such as "Removing work_kind and
/// retrying". Chat prose written after a failed tool call and before the
/// coordinator's next tool call is held. The next call drops it. The end of the
/// turn, or a message too long to be a retry note, releases it unchanged, so a real
/// explanation is never lost. Instructions and error replies already tell the
/// model not to narrate; this keeps the feed clean when it does anyway.
#[derive(Default)]
struct RecoveryNarration {
    enabled: bool,
    failed: bool,
    held: Vec<Value>,
    held_bytes: usize,
}

impl RecoveryNarration {
    /// Longest chat prose held as a possible retry note.
    const MAX_HELD: usize = 600;

    fn coordinator(enabled: bool) -> Self {
        Self {
            enabled,
            ..Self::default()
        }
    }

    fn push(&mut self, params: Value) -> Vec<Value> {
        if !self.enabled {
            return vec![params];
        }
        let update = &params["update"];
        match update["sessionUpdate"].as_str() {
            Some("tool_call_update") => {
                self.failed |= update["status"] == "failed";
                vec![params]
            }
            Some("tool_call") => {
                self.failed = false;
                self.held.clear();
                self.held_bytes = 0;
                vec![params]
            }
            Some("agent_message_chunk") if update["content"]["type"] == "text" && self.failed => {
                let length = update["content"]["text"].as_str().map_or(0, str::len);
                if self.held_bytes + length > Self::MAX_HELD {
                    // Substantive prose, not a retry note: show it in order.
                    self.failed = false;
                    self.held_bytes = 0;
                    let mut visible = std::mem::take(&mut self.held);
                    visible.push(params);
                    return visible;
                }
                self.held_bytes += length;
                self.held.push(params);
                Vec::new()
            }
            _ => vec![params],
        }
    }

    fn finish(&mut self) -> Vec<Value> {
        self.failed = false;
        self.held_bytes = 0;
        std::mem::take(&mut self.held)
    }
}

/// During reconciliation, the coordinator's ordinary streamed prose is only a
/// draft. Publishing it would make a failed or retried synthesis look like a
/// second final answer. Runtime-owned synthesis/answer results are delivered by
/// the tool path; questions, steering replies and tool rows remain observable.
fn suppress_reconciling_coordinator_prose(
    reconciling_coordinator: bool,
    handoff: Option<i64>,
    params: &Value,
) -> bool {
    reconciling_coordinator
        && handoff.is_none()
        && params["update"]["sessionUpdate"] == "agent_message_chunk"
        && params["update"]["content"]["type"] == "text"
}

#[cfg(test)]
mod reconciling_delivery_tests {
    use super::*;

    #[test]
    fn published_question_filters_only_the_entire_acknowledgement_on_this_turn() {
        use crate::native_turn_guard::{Outcome, TurnGuard, TurnLimits};
        let guard = TurnGuard::new(TurnLimits::default(), false);
        let call = guard.enter("user_question_request").unwrap();
        call.finish(
            "user_question_request",
            1,
            Outcome::Refused("invalid_question"),
        );
        assert!(!guard.question_published());
        let receipt = json!({"structuredContent":{"state":"WAITING_USER","question_id":"q"}});
        call.finish("user_question_request", 2, Outcome::Result(&receipt));
        assert!(guard.question_published());

        let chunk = |part| {
            json!({"sessionId":"s","update":{
                "sessionUpdate":"agent_message_chunk","messageId":"m",
                "content":{"type":"text","text":part}
            }})
        };
        let first = chunk("Я задал вам вопрос о том, ");
        let second = chunk("как продолжать задачу.");
        let progress = chunk("\n\nПроверки на тестовом сервере уже завершились.");
        let mut filter = QuestionNarration::default();
        assert!(filter
            .push(first.clone(), guard.question_published())
            .is_empty());
        assert!(filter
            .push(second.clone(), guard.question_published())
            .is_empty());
        assert!(filter.finish().is_empty());

        assert!(filter.push(first.clone(), true).is_empty());
        assert!(filter.push(second.clone(), true).is_empty());
        assert_eq!(
            filter.push(progress.clone(), true),
            vec![first.clone(), second.clone(), progress],
        );
        assert!(filter.finish().is_empty());

        // The continuation after the owner's answer starts a new turn.
        guard.begin_turn();
        call.finish("user_question_request", 2, Outcome::Result(&receipt));
        assert!(!guard.question_published());
        assert_eq!(
            filter.push(first.clone(), guard.question_published()),
            vec![first]
        );
        assert_eq!(
            filter.push(second.clone(), guard.question_published()),
            vec![second]
        );
        assert!(filter.finish().is_empty());
    }

    fn prose(id: &str, text: &str) -> Value {
        json!({"sessionId":"s","update":{
            "sessionUpdate":"agent_message_chunk","messageId":id,
            "content":{"type":"text","text":text}
        }})
    }
    fn call(id: &str) -> Value {
        json!({"sessionId":"s","update":{"sessionUpdate":"tool_call","toolCallId":id,"status":"pending"}})
    }
    fn call_update(id: &str, status: &str) -> Value {
        json!({"sessionId":"s","update":{"sessionUpdate":"tool_call_update","toolCallId":id,"status":status}})
    }

    #[test]
    fn recovery_prose_after_a_failed_call_is_dropped_when_the_coordinator_calls_again() {
        let mut filter = RecoveryNarration::coordinator(true);
        // Before any failure the coordinator's prose is shown as written.
        let intro = prose("m0", "Checking the plan.");
        assert_eq!(filter.push(intro.clone()), vec![intro]);
        let first = call("c1");
        assert_eq!(filter.push(first.clone()), vec![first]);
        let failed = call_update("c1", "failed");
        assert_eq!(filter.push(failed.clone()), vec![failed]);
        // The owner's screenshots: "Removing work_kind and retrying", "Need to add delivers".
        assert!(filter.push(prose("m1", "Removing work_kind ")).is_empty());
        assert!(filter.push(prose("m1", "and retrying.")).is_empty());
        let retry = call("c2");
        assert_eq!(filter.push(retry.clone()), vec![retry]);
        assert!(filter.finish().is_empty(), "the retry dropped the note");
        // The repeated call succeeded; later prose is an ordinary message again.
        let done = call_update("c2", "completed");
        assert_eq!(filter.push(done.clone()), vec![done]);
        let answer = prose("m2", "The plan is accepted.");
        assert_eq!(filter.push(answer.clone()), vec![answer]);
    }

    #[test]
    fn prose_after_a_failed_call_is_released_when_no_call_follows() {
        let mut filter = RecoveryNarration::coordinator(true);
        filter.push(call_update("c1", "failed"));
        let note = prose("m1", "I cannot read that file; it does not exist.");
        assert!(filter.push(note.clone()).is_empty());
        assert_eq!(filter.finish(), vec![note]);
        assert!(filter.finish().is_empty());
    }

    #[test]
    fn a_long_explanation_after_a_failed_call_is_shown_in_order() {
        let mut filter = RecoveryNarration::coordinator(true);
        filter.push(call_update("c1", "failed"));
        let head = prose("m1", "First part. ");
        assert!(filter.push(head.clone()).is_empty());
        let long = prose("m1", &"x".repeat(RecoveryNarration::MAX_HELD));
        assert_eq!(filter.push(long.clone()), vec![head, long]);
        // The failure is behind it: later chunks are not held.
        let more = prose("m1", "More.");
        assert_eq!(filter.push(more.clone()), vec![more]);
        assert!(filter.finish().is_empty());
    }

    #[test]
    fn a_completed_call_or_a_worker_stream_never_holds_prose() {
        let mut filter = RecoveryNarration::coordinator(true);
        filter.push(call_update("c1", "completed"));
        let note = prose("m1", "Done reading.");
        assert_eq!(filter.push(note.clone()), vec![note]);
        let mut worker = RecoveryNarration::coordinator(false);
        worker.push(call_update("c1", "failed"));
        let text = prose("m1", "Retrying.");
        assert_eq!(worker.push(text.clone()), vec![text]);
        assert!(worker.finish().is_empty());
    }

    fn message() -> Value {
        json!({"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"draft"}}})
    }

    #[test]
    fn suppresses_only_unsteered_coordinator_prose() {
        assert!(suppress_reconciling_coordinator_prose(
            true,
            None,
            &message()
        ));
        assert!(!suppress_reconciling_coordinator_prose(
            false,
            None,
            &message()
        ));
        assert!(!suppress_reconciling_coordinator_prose(
            true,
            Some(7),
            &message()
        ));
        assert!(!suppress_reconciling_coordinator_prose(
            true,
            None,
            &json!({"update":{"sessionUpdate":"tool_call","toolCallId":"tool"}}),
        ));
        assert!(!suppress_reconciling_coordinator_prose(
            true,
            None,
            &json!({"update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"question"}}}),
        ));
    }

    #[test]
    fn refused_synthesis_draft_is_not_a_second_result_but_tool_rows_survive() {
        // A coordinator may stream a draft, receive a synthesis refusal, and
        // then stream the same draft again before the accepted submission.
        // Delivery keeps neither prose copy, while retaining the refusal,
        // accepted tool update, and owner-question rows needed to resume.
        let updates = vec![
            message(),
            json!({"update":{"sessionUpdate":"tool_call_update","toolCallId":"synthesis-refused","status":"failed"}}),
            message(),
            json!({"update":{"sessionUpdate":"tool_call_update","toolCallId":"synthesis-accepted","status":"completed"}}),
            json!({"update":{"sessionUpdate":"tool_call","toolCallId":"owner-question","name":"user_question_request"}}),
        ];
        let delivered: Vec<_> = updates
            .iter()
            .filter(|update| !suppress_reconciling_coordinator_prose(true, None, update))
            .collect();
        assert_eq!(delivered.len(), 3);
        assert_eq!(delivered[0]["update"]["toolCallId"], "synthesis-refused");
        assert_eq!(delivered[1]["update"]["toolCallId"], "synthesis-accepted");
        assert_eq!(delivered[2]["update"]["name"], "user_question_request");
    }
}
/// A guidance observer may succeed on a reader whose queue drained first.
/// While preparing the still-unsent prompt, another reader's rejected
/// admission is not proof that authority or the session was lost.
async fn session_state_read<T: Send + 'static>(
    executor: &StoreExecutor,
    wait: bool,
    body: impl FnOnce(&rusqlite::Connection) -> CoreResult<T> + Clone + Send + 'static,
) -> CoreResult<T> {
    session_store_read(executor, wait, move |store| store.read(body)).await
}

async fn session_store_read<T: Send + 'static>(
    executor: &StoreExecutor,
    wait: bool,
    body: impl FnOnce(&cortex_core::Store) -> CoreResult<T> + Clone + Send + 'static,
) -> CoreResult<T> {
    loop {
        match executor.read_store(body.clone()) {
            Ok(receipt) => return receive(receipt).await,
            Err(error) if wait && error.code() == "busy" => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Fencing and reservation settlement are owned cleanup, not best-effort
/// interactive writes. Retry only a rejected queue admission, never a job that
/// already ran (or one whose receipt was lost).
async fn session_state_write<T: Send + 'static>(
    executor: &StoreExecutor,
    body: impl FnOnce(&rusqlite::Transaction<'_>) -> CoreResult<T> + Clone + Send + 'static,
) -> CoreResult<T> {
    loop {
        match executor.write(body.clone()) {
            Ok(receipt) => return receive(receipt).await,
            Err(error) if error.code() == "busy" => {
                tokio::time::sleep(Duration::from_millis(50)).await
            }
            Err(error) => return Err(error),
        }
    }
}

pub(super) struct WorkerTurnEnding {
    pub cause: &'static str,
    pub prompt_failure: Option<PromptFailure>,
    pub service: tokio::sync::watch::Receiver<bool>,
}

#[derive(Clone)]
enum AttemptEnding {
    Worker {
        cause: &'static str,
        prompt_failure: Option<PromptFailure>,
        diagnostics: cortex_engine::engine::DiagnosticSnapshot,
    },
    Observed(&'static str, &'static str, Value),
    UnconfirmedGuidance {
        diagnostics: cortex_engine::engine::DiagnosticSnapshot,
        service: tokio::sync::watch::Receiver<bool>,
        batch: tokio::sync::watch::Receiver<bool>,
    },
}

async fn settle(
    executor: &StoreExecutor,
    c: Credential,
    reservation: String,
    observation: ProcessObservation,
    provider_limit: Option<cortex_engine::ProviderLimit>,
    attempt_ending: Option<AttemptEnding>,
) -> CoreResult<()> {
    session_state_write(executor, move |db| {
        // The scheduler can retry as soon as termination commits. Resolve
        // the cause in this transaction, never in a later queued write.
        let mut worker_ending = None;
        if let Some(ending) = attempt_ending {
            if observation != ProcessObservation::ConfirmedExited {
                return Err(CoreError::Refused("attempt_ending_process_unconfirmed"));
            }
            let (task, assignment, attempt): (String, String, String) = db.query_row(
                "SELECT task_id,assignment_id,attempt_id FROM trusted_channels
                 WHERE channel_id=? AND role='worker' AND assignment_id IS NOT NULL",
                [&c.channel_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            let details = match ending {
                AttemptEnding::Worker { cause, prompt_failure, diagnostics } => {
                    worker_ending = Some((assignment.clone(), cause, prompt_failure, diagnostics));
                    None
                }
                AttemptEnding::Observed(cause, class, facts) => Some((cause, class, facts)),
                AttemptEnding::UnconfirmedGuidance { diagnostics, service, batch } => {
                    let facts = crate::native_runtime::worker_ending_facts(db, &task, &c.channel_id, &attempt)?;
                    let live: bool = db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
                         WHERE n.task_id=? AND n.assignment_ref=? AND n.revision=t.revision
                           AND t.state IN ('EXECUTING','REVIEWING') AND n.status='running' AND n.result_json IS NULL)",
                        (&task, &assignment), |r| r.get(0),
                    )?;
                    if live && !*service.borrow() && !*batch.borrow() && facts["owner_paused"] != true {
                        let cause = crate::native_owner_controls::GUIDANCE_PREEMPTION_UNCONFIRMED;
                        let class = crate::native_runtime::worker_ending_class(cause, &facts);
                        let mut facts = facts;
                        facts["cause"] = json!(cause);
                        facts["exit"] = json!(diagnostics.exit);
                        facts["exited_unprompted"] = json!(diagnostics.exited_unprompted);
                        facts["transport_close"] = json!(diagnostics.transport_close);
                        facts["stderr_bytes"] = json!(diagnostics.stderr_bytes);
                        facts["stderr_tail"] = json!(crate::native_runtime::stderr_tail(&diagnostics.stderr_tail));
                        Some((cause, class, facts))
                    } else {
                        None
                    }
                }
            };
            if let Some((cause, class, facts)) = details {
                scheduler::retry::record_attempt_ending_tx(
                    db, &task, &assignment, &attempt, cause, class, &facts,
                )?;
            }
        }
        channels::revoke_tx(db, &c.channel_id)?;
        db.execute("UPDATE capsule_deliveries SET state='superseded',reason='session_settled',updated_at=?
            WHERE engine_session_ref IN (SELECT 'native:'||attempt_id||':'||engine_session_ref
                FROM delegation_provisioning WHERE channel_id=?) AND state IN ('built','transmitted','delivery_confirmed')",
            (cortex_core::now(),&c.channel_id))?;
        scheduler::settle_tx(db, &reservation, observation)?;
        db.execute(
            "UPDATE delegation_provisioning SET status=?,updated_at=? WHERE channel_id=?",
            (
                if observation == ProcessObservation::ConfirmedExited {
                    "terminated"
                } else {
                    "ambiguous"
                },
                cortex_core::now(),
                &c.channel_id,
            ),
        )?;
        if let Some(limit) = provider_limit {
            let task: String = db.query_row(
                "SELECT task_id FROM trusted_channels WHERE channel_id=?",
                [&c.channel_id], |row| row.get(0),
            )?;
            lifecycle::event_tx(db, &task, "NATIVE_PROVIDER_ROUTE_REFUSED", json!({
                "channel_id":c.channel_id,
                "reason":match limit.kind {
                    cortex_engine::LimitKind::Rate => "provider_rate_limited",
                    cortex_engine::LimitKind::Quota => "provider_quota_limited",
                },
                "retry_after_seconds":limit.retry_after_seconds, "resets_at":limit.resets_at_unix_seconds
            }))?;
        }
        // A removed receiver or interrupted prompt cannot leave a durable queue
        // looking deliverable after its exact worker process has settled.
        let pending=db.prepare("SELECT q.task_id,json_extract(q.payload_json,'$.request') FROM runtime_events q
            JOIN delegation_provisioning p ON p.task_id=q.task_id AND p.channel_id=?
            WHERE q.type='NATIVE_GUIDANCE_QUEUED' AND json_extract(q.payload_json,'$.worker') IN (p.idempotency_key,p.attempt_id)
            AND NOT EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=q.task_id AND e.type='NATIVE_GUIDANCE_SETTLED'
                AND json_extract(e.payload_json,'$.request')=json_extract(q.payload_json,'$.request'))")?
            .query_map([&c.channel_id],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?)))?
            .collect::<Result<Vec<_>,_>>()?;
        for (task,request) in pending {
            lifecycle::event_tx(db,&task,"NATIVE_GUIDANCE_SETTLED",json!({"request":request,"delivered":false}))?;
        }
        let worker: Option<(String, String)> = db.query_row(
            "SELECT task_id,attempt_id FROM trusted_channels WHERE channel_id=? AND role='worker'",
            [&c.channel_id], |r| Ok((r.get(0)?,r.get(1)?)),
        ).optional()?;
        if let Some((task, attempt)) = worker {
            if observation == ProcessObservation::ConfirmedExited {
                waits::dependency::park_settled(db, &task, Some(&c.channel_id))?;
                waits::external_job_watch::park_settled(db, &task, Some(&c.channel_id))?;
            }
            // Parking clears the assignment of a continuing wait. Check for an
            // unfinished attempt only after that handoff, before commit.
            if let Some((assignment, cause, prompt_failure, diagnostics)) = worker_ending {
                crate::native_runtime::Runtime::record_worker_ending_tx(
                    db, &task, &assignment, &c.channel_id, &attempt, cause, prompt_failure, diagnostics,
                )?;
            }
            for item in lifecycle::steering::pending_guidance(db, &task, &attempt)? {
                lifecycle::event_tx(db, &task, "NATIVE_COORDINATOR_GUIDANCE_SETTLED",
                    json!({"guidance_id":item["guidance_id"],"attempt":attempt,
                           "channel_id":c.channel_id,"outcome":"unconfirmed"}))?;
            }
        }
        Ok(())
    }).await
}
/// Concrete default-deny composition. Unsupported tools are not advertised.
fn waits_ref<'a>(arguments: &'a Value, key: &str) -> CoreResult<&'a str> {
    arguments[key]
        .as_str()
        .filter(|v| !v.is_empty() && v.chars().count() <= 128)
        .ok_or(CoreError::Refused("invalid_worker_wait"))
}

enum BatchMember {
    Reply(Value),
    ProjectRead(Option<crate::native_project::ProjectRead>),
}

/// Reads that need no owner decision and no ordering against a command or
/// mutation. A batch qualifies only when every member does.
fn independent_read_at(root: &std::path::Path, name: &str, arguments: &Value) -> bool {
    // A batch is independent only when every member is itself an
    // independent read; any other member keeps the whole batch a barrier.
    (name == "read_batch"
        && arguments["calls"].as_array().is_some_and(|calls| {
            !calls.is_empty()
                && calls.iter().all(|call| {
                    let Some(tool) = call["tool"].as_str() else {
                        return false;
                    };
                    tool != "read_batch" && independent_read_at(root, tool, &call["arguments"])
                })
        }))
        || name == crate::native_related::TOOL
        || name == cortex_core::workspace::worktrees::assignments::READ_DEPENDENCY_FILE
        || crate::native_documents::read_only(name)
        || matches!(name, "read_skill" | "list_route_options")
        // The session's own retained output and recovery capsule: reads of this
        // channel's data that write no project state and need no owner decision.
        // `command_status` (it imports unobserved command outcomes) and `project_git`
        // (a supervised command with receipts) stay ordered barriers.
        || matches!(name, "read_capsule" | "read_large_output")
        || (matches!(name, "project_read" | "project_search" | "project_glob")
            && arguments["path"].as_str().is_none_or(|path| path == "."
                || (!path.starts_with('/')
                    && crate::native_project::safe(path).is_ok()
                    && crate::native_project::protected(root, path).is_none()))
            && name != "project_read")
        || (name == "project_read"
            && arguments["path"].as_str().is_some_and(|path| {
                !path.starts_with('/')
                    && crate::native_project::safe(path).is_ok()
                    && crate::native_project::protected(root, path).is_none()
            }))
}

struct CorePolicy {
    assignment_files: Arc<crate::native_sources::AssignmentFiles>,
    mcp: crate::native_mcp::Registry,
    shared_file_proposal: bool,
    worker_question: tokio::sync::Mutex<()>,
    workspace_state: Option<PathBuf>,
    commands: crate::native_commands::Running,
    worker_stops: WorkerStops,
    routes: Option<Arc<dyn crate::native_runtime::NativeRoutes>>,
    permissions: Option<Arc<dyn ClientPermissions>>,
    executor: Arc<StoreExecutor>,
    credential: Credential,
    root: PathBuf,
    project_skills: std::sync::OnceLock<Arc<crate::native_skills::StartupCatalogue>>,
    logical: PathBuf,
    worktree: Option<String>,
    owner: OwnerEpoch,
    protected_roots: Vec<PathBuf>,
    engine: cortex_engine::environment::EngineKind,
    ordinary_coordinator: bool,
    shown_phase: coordinator_delivery::ShownPhase,
    /// Wire session bound to this channel, for display-only gateway observations.
    display_session: std::sync::OnceLock<String>,
    /// External MCP servers attached to this session, set by the start attempt
    /// that launched it before the session is bound.
    mcp_servers: std::sync::Mutex<Vec<String>>,
    activity: Arc<std::sync::atomic::AtomicBool>,
    /// Owner-asked native requests of this session: which are open and which the
    /// owner denied.
    owner_requests: OwnerRequests,
    /// Per-turn bounds on repeated calls, call volume and silence.
    turn_guard: crate::native_turn_guard::TurnGuard,
    /// Unchanged-repeat answers and batching tips of this channel.
    round_trips: crate::native_round_trips::RoundTrips,
    guidance_changed: Arc<tokio::sync::Notify>,
    dependency_changed: Arc<tokio::sync::Notify>,
    #[cfg(feature = "test-observations")]
    project_read_observer: Option<ProjectReadObserver>,
    #[cfg(test)]
    guidance_read_busy: Arc<tokio::sync::Notify>,
    #[cfg(test)]
    guidance_read_idle: Arc<tokio::sync::Notify>,
}
impl CorePolicy {
    /// Record one refused coordinator `plan_submit` (after its write rolled back).
    /// Best effort: a failure to record never changes the refusal the coordinator sees.
    async fn record_plan_refusal(&self, task: &str, code: &'static str) {
        let task = task.to_owned();
        if let Ok(write) = self
            .executor
            .write(move |db| crate::native_route_request::plan_refused_tx(db, &task, code))
        {
            let _ = write.await;
        }
    }

    fn worktree_receipt(&self) -> Option<Value> {
        self.worktree.as_ref().map(|id| {
            json!({
                "id":id,"root":self.root,"logical":self.logical,"owner_epoch":self.owner.epoch,
            })
        })
    }

    async fn prompt_identity(&self, guided: bool) -> cortex_engine::Result<Identity> {
        if !guided || self.worktree.is_some() {
            return self.check(true).await;
        }
        let c = self.credential.clone();
        session_store_read(&self.executor, true, move |store| store.channel_identity(&c, true))
        .await
        .map_err(engine_error)
    }

    async fn check(&self, ready: bool) -> cortex_engine::Result<Identity> {
        if self.worktree.is_some() {
            return self.identity(ready).await;
        }
        let c = self.credential.clone();
        receive(
            self.executor
                .read_store(move |store| store.channel_identity(&c, ready))
                .map_err(engine_error)?,
        )
        .await
        .map_err(engine_error)
    }

    /// Keep a bound planning process alive for its closing reply. Gateway and
    /// native permission decisions still authenticate the revoked credential.
    async fn draining_plan_prompt(&self) -> cortex_engine::Result<bool> {
        if !self.ordinary_coordinator {
            return Ok(false);
        }
        let Some(session) = self.display_session.get().cloned() else {
            return Ok(false);
        };
        if !self.mcp_servers.lock().unwrap().is_empty() {
            return Ok(false);
        }
        let task = self.credential.display_task().to_owned();
        let channel = self.credential.channel_id.clone();
        let owner = self.owner.clone();
        let worktree = self.worktree.clone();
        let root = self.root.clone();
        receive(
            self.executor.read_store(move |store| store.read(|db| {
                if !lifecycle::plan::coordinator_handed_off(db, &task, &channel)? {
                    return Ok(false);
                }
                let bound: bool = db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM trusted_channels c
                     JOIN task_owners o ON o.task_id=c.task_id AND o.epoch=c.owner_epoch
                     JOIN runtime_tasks t ON t.task_id=c.task_id
                     JOIN delegation_provisioning p ON p.task_id=c.task_id AND p.channel_id=c.channel_id
                         AND p.attempt_id=c.attempt_id AND p.owner_epoch=c.owner_epoch
                     WHERE c.task_id=?1 AND c.channel_id=?2 AND p.engine_session_ref=?3
                       AND c.owner_epoch=?4 AND o.owner_ref=?5 AND c.role='coordinator'
                       AND c.revoked_at IS NOT NULL AND p.role_id='orchestrator'
                       AND p.step='ready' AND p.status='ready'
                       AND (c.expires_at IS NULL OR c.expires_at>?6)
                       AND t.state IN ('PLAN_READY','EXECUTING','REVIEWING')
                       AND NOT EXISTS(SELECT 1 FROM task_stopped WHERE task_id=c.task_id))",
                    (&task, &channel, &session, owner.epoch, &owner.owner, cortex_core::now()),
                    |row| row.get(0),
                )?;
                if let Some(expected) = worktree.filter(|_| bound) {
                    let checkout = cortex_core::workspace::worktrees::resolve_for_assignment_on(
                        db, store.key(), &task, &owner, None,
                    )?;
                    return Ok(checkout.path() == root
                        && checkout.worktree.as_ref().map(|tree| &tree.id) == Some(&expected));
                }
                Ok(bound)
            })).map_err(engine_error)?,
        )
        .await
        .map_err(engine_error)
    }
}
/// The native permission requests of one session that went to the owner. A request
/// the owner denied is final for the session's attempt: the same request asked
/// again is refused without a card. A request identical to one still open waits
/// for that card's answer instead of raising a second one.
#[derive(Default)]
struct OwnerRequests {
    /// (denied, open) request fingerprints.
    state: std::sync::Mutex<(
        std::collections::HashSet<String>,
        std::collections::HashSet<String>,
    )>,
}
enum Claim<'a> {
    /// The owner already denied this request.
    Denied,
    /// An identical request is open now.
    Open,
    /// This request raises the card; the claim is released when dropped.
    Owned(OpenRequest<'a>),
}
struct OpenRequest<'a> {
    owner: &'a OwnerRequests,
    fingerprint: String,
}
impl Drop for OpenRequest<'_> {
    fn drop(&mut self) {
        self.owner.state.lock().unwrap().1.remove(&self.fingerprint);
    }
}
impl OwnerRequests {
    fn claim(&self, fingerprint: &str) -> Claim<'_> {
        let mut state = self.state.lock().unwrap();
        if state.0.contains(fingerprint) {
            Claim::Denied
        } else if !state.1.insert(fingerprint.to_owned()) {
            Claim::Open
        } else {
            Claim::Owned(OpenRequest {
                owner: self,
                fingerprint: fingerprint.to_owned(),
            })
        }
    }
    fn denied(&self, fingerprint: &str) {
        self.state.lock().unwrap().0.insert(fingerprint.to_owned());
    }
}
#[cfg(test)]
mod owner_request_tests {
    use super::*;
    #[test]
    fn an_open_request_is_not_raised_twice_and_a_denied_one_is_final() {
        let requests = OwnerRequests::default();
        let first = requests.claim("a");
        assert!(matches!(first, Claim::Owned(_)));
        assert!(matches!(requests.claim("a"), Claim::Open));
        assert!(matches!(requests.claim("b"), Claim::Owned(_)));
        requests.denied("a");
        drop(first);
        assert!(matches!(requests.claim("a"), Claim::Denied));
        assert!(matches!(requests.claim("b"), Claim::Owned(_)));
    }
}
/// A codex-acp (2.6.0) standalone MCP tool-call approval for this session's `cortex`
/// server, in the exact shape the adapter builds it (`ElicitationReporter.permission`
/// with no correlated call): call id `elicitation:<session>:cortex:<n>`, kind `execute`,
/// status `pending`, title `MCP tool call approval`, no tool name, and a raw input of
/// only the server name, Codex's message and an empty (or null) form schema.
fn standalone_cortex_approval(request: &Value, session: &str) -> bool {
    let call = &request["toolCall"];
    let input = &call["rawInput"];
    let schema = &input["schema"];
    request["_meta"]["is_mcp_tool_approval"] == true
        && call["toolCallId"]
            .as_str()
            .and_then(|id| id.strip_prefix(&format!("elicitation:{session}:cortex:")))
            .is_some_and(|sequence| sequence.parse::<u64>().is_ok_and(|n| n > 0))
        && call["kind"] == "execute"
        && call["status"] == "pending"
        && call["title"] == "MCP tool call approval"
        && call.get("name").is_none()
        && input["serverName"] == "cortex"
        && input["description"].is_string()
        && (input.get("schema").is_some_and(Value::is_null)
            || (schema["type"] == "object"
                && schema["properties"]
                    .as_object()
                    .is_some_and(|p| p.is_empty())))
}
/// The allow option of a request the access mode allows because it names a
/// channel-bound MCP tool (rule `channel_mcp`), from the same classification the
/// decision path applies; `None` for every other request, including a channel tool
/// whose request offers no allow option.
fn auto_channel_allow(
    request: &Value,
    i: &Identity,
    access: &str,
    engine: cortex_engine::environment::EngineKind,
    root: &std::path::Path,
    mcp_servers: &[String],
) -> Option<String> {
    use cortex_engine::permission::{self, Action};
    if engine == EngineKind::OpenCode {
        if let Some(option) =
            crate::native_opencode_permission::gateway_once(request, i, mcp_servers)
        {
            return Some(option);
        }
    }
    // The pinned Codex adapter sends a standalone, server-bound tool approval when it
    // cannot correlate the approval with one started MCP item (for example several
    // Cortex calls of one Code Mode script in flight at once). It names the server but
    // not the tool. Permit it only for this session's own `cortex` gateway, for any
    // role, and only for this single request: the gateway authenticates the channel
    // and validates the exact operation inside the call, as for a correlated one.
    // Another server's standalone approval is never allowed here.
    if engine == cortex_engine::environment::EngineKind::Codex
        && i.session
            .as_deref()
            .is_some_and(|session| standalone_cortex_approval(request, session))
    {
        return permission::allow_option(request).filter(|option| option == "allow_once");
    }
    let read_only = crate::native_engine_policy::read_only(i);
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|h| h.is_absolute());
    let class = |p: &std::path::Path| crate::native_engine_policy::path_class(root, p);
    let verdict = permission::classify(
        request,
        &permission::Facts {
            access,
            read_only,
            consultant: matches!(
                i.profile.as_deref(),
                Some("worker-senior-consultant" | "senior-consultant")
            ),
            root,
            home: home.as_deref(),
            mcp_servers,
            class: &class,
        },
    );
    (matches!(verdict.action, Action::Allow) && verdict.rule == "channel_mcp")
        .then(|| permission::allow_option(request))
        .flatten()
}
#[cfg(test)]
mod standalone_mcp_approval_tests {
    use super::*;

    const SESSION: &str = "01a264be-9b15-7ea0-8f67-44ec59d142ae";

    /// The request codex-acp 2.6.0 sent on 2026-12-11 for a worker's
    /// `mcp__cortex__command_run` issued in one Code Mode script beside other Cortex
    /// calls (so it could not correlate the approval with one started item): built by
    /// `buildMcpPermissionRequest` from Codex 0.166.0's elicitation, whose fallback
    /// message names the tool. The runtime recorded it as kind `execute`, tool null.
    fn observed(server: &str, sequence: u64) -> Value {
        let message = format!("Allow the {server} MCP server to run tool \"command_run\"?");
        json!({"sessionId":SESSION,
            "toolCall":{"toolCallId":format!("elicitation:{SESSION}:{server}:{sequence}"),
                "kind":"execute","status":"pending","title":"MCP tool call approval",
                "rawInput":{"serverName":server,"description":message,
                    "schema":{"type":"object","properties":{}}},
                "content":[{"type":"content","content":{"type":"text","text":message}}]},
            "_meta":{"is_mcp_tool_approval":true},
            "options":[
                {"optionId":"allow_once","name":"Allow","kind":"allow_once"},
                {"optionId":"allow_session","name":"Allow for this session","kind":"allow_always"},
                {"optionId":"allow_always","name":"Always allow","kind":"allow_always"},
                {"optionId":"cancel","name":"Cancel","kind":"reject_once"}]})
    }

    fn worker(role: &str, profile: &str) -> Identity {
        Identity {
            task: "t_9d3f5e9f83a7445d83083b63fea081c4".into(),
            attempt: "a".into(),
            principal: "worker".into(),
            epoch: 1,
            role: role.into(),
            profile: Some(profile.into()),
            stage: Some("execution".into()),
            read_only: false,
            assignment: Some("k".into()),
            session: Some(SESSION.into()),
        }
    }

    fn allow(request: &Value, i: &Identity, engine: EngineKind) -> Option<String> {
        auto_channel_allow(
            request,
            i,
            "guarded",
            engine,
            std::path::Path::new("/nonexistent/project"),
            &["codebase-memory-mcp".to_owned()],
        )
    }

    /// The owner's card came from exactly this request: a worker's standalone
    /// approval for the session's own `cortex` gateway is now allowed once, in every
    /// role (the gateway checks the call), and never with a remembered option.
    #[test]
    fn a_workers_standalone_cortex_approval_is_allowed_once() {
        let request = observed("cortex", 4);
        for (role, profile) in [
            ("worker", "worker-general"),
            ("worker", "worker-reviewer"),
            ("coordinator", "coordinator"),
            ("worker", "worker-senior-consultant"),
        ] {
            assert_eq!(
                allow(&request, &worker(role, profile), EngineKind::Codex).as_deref(),
                Some("allow_once"),
                "{profile}"
            );
        }
    }

    #[test]
    fn other_servers_sessions_shapes_and_engines_are_not_allowed() {
        let i = worker("worker", "worker-general");
        // An attached external server, or one nobody attached, is never allowed here.
        for server in ["codebase-memory-mcp", "unattached", "cortex2"] {
            assert_eq!(
                allow(&observed(server, 1), &i, EngineKind::Codex),
                None,
                "{server}"
            );
        }
        // Another session's sequence, a zero or non-numeric sequence.
        for id in [
            "elicitation:another-session:cortex:1".to_owned(),
            format!("elicitation:{SESSION}:cortex:0"),
            format!("elicitation:{SESSION}:cortex:x"),
            format!("{SESSION}:elicitation:cortex:1"),
        ] {
            let mut r = observed("cortex", 1);
            r["toolCall"]["toolCallId"] = json!(id);
            assert_eq!(allow(&r, &i, EngineKind::Codex), None, "{id}");
        }
        // Any change of the adapter's exact shape.
        let changes: [(&str, Value); 6] = [
            ("/toolCall/kind", json!("edit")),
            ("/toolCall/status", json!("in_progress")),
            ("/toolCall/title", json!("Question from MCP server")),
            ("/toolCall/rawInput/serverName", json!("other")),
            (
                "/toolCall/rawInput/schema",
                json!({"type":"object","properties":{"a":{}}}),
            ),
            ("/_meta/is_mcp_tool_approval", json!(false)),
        ];
        for (pointer, value) in changes {
            let mut r = observed("cortex", 1);
            *r.pointer_mut(pointer).unwrap() = value;
            assert_eq!(allow(&r, &i, EngineKind::Codex), None, "{pointer}");
        }
        let mut named = observed("cortex", 1);
        named["toolCall"]["name"] = json!("Bash");
        assert_eq!(allow(&named, &i, EngineKind::Codex), None);
        // The shape is codex-acp's; another engine's request is classified as before.
        assert_eq!(allow(&observed("cortex", 1), &i, EngineKind::Claude), None);
        // Without a bound session nothing matches.
        let mut unbound = i.clone();
        unbound.session = None;
        assert_eq!(
            allow(&observed("cortex", 1), &unbound, EngineKind::Codex),
            None
        );
    }
}
impl PermissionPolicy for CorePolicy {
    fn authority(&self) -> FutureResult<'_, ()> {
        Box::pin(async move {
            // The engine closes the turn on any error here. A saturated reader queue is a
            // transient admission failure of this poll, not a revocation: the next poll
            // decides. Only a definite refusal ends the process.
            let checked = if self.worktree.is_none() {
                let c = self.credential.clone();
                let read = match self
                    .executor
                    .read_store(move |store| store.channel_identity(&c, false))
                {
                    Ok(read) => read,
                    Err(error) if error.code() == "busy" => return Ok(()),
                    Err(error) => return Err(engine_error(error)),
                };
                match receive(read).await {
                    Ok(_) => return Ok(()),
                    Err(error) if error.code() == "busy" => return Ok(()),
                    Err(error) => Err(engine_error(error)),
                }
            } else {
                self.check(false).await
            };
            if checked.is_err() && self.draining_plan_prompt().await? {
                return Ok(());
            }
            checked.map(|_| ())
        })
    }

    fn completed_prompt(&self, session: &str) -> FutureResult<'_, bool> {
        let session = session.to_owned();
        let channel = self.credential.channel_id.clone();
        let owner = self.owner.clone();
        let worktree = self.worktree.clone();
        let root = self.root.clone();
        Box::pin(async move {
            // A live external server may still admit its own calls while the
            // Cortex channel is revoked. Its process retains immediate shutdown.
            if !self.mcp_servers.lock().unwrap().is_empty() {
                return Ok(false);
            }
            // Only the monitor and the final read-only write observation use this.
            // Broker calls and permission decisions still require live authority.
            receive(self.executor.read_store(move |store| store.read(|db| {
                let accepted: Option<(String, String)> = db.query_row(
                    "SELECT c.task_id,c.assignment_id FROM trusted_channels c
                     JOIN task_owners o ON o.task_id=c.task_id AND o.epoch=c.owner_epoch
                     JOIN runtime_tasks t ON t.task_id=c.task_id
                     JOIN delegation_provisioning p ON p.task_id=c.task_id AND p.attempt_id=c.attempt_id
                        AND p.channel_id=c.channel_id AND p.owner_epoch=c.owner_epoch
                     JOIN runtime_nodes n ON n.task_id=c.task_id AND n.assignment_ref=c.assignment_id
                        AND n.revision=t.revision AND n.role=p.role_id AND n.assignment_ref=p.idempotency_key
                     WHERE c.channel_id=?1 AND p.engine_session_ref=?2 AND c.owner_epoch=?3 AND o.owner_ref=?4
                       AND c.role='worker' AND c.revoked_at IS NOT NULL AND p.status='ready'
                       AND (c.expires_at IS NULL OR c.expires_at>?5)
                       AND n.status IN ('completed','failed') AND n.result_json IS NOT NULL
                       AND t.state IN ('EXECUTING','REVIEWING')
                       AND NOT EXISTS(SELECT 1 FROM task_stopped WHERE task_id=c.task_id)
                       AND EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=c.task_id
                         AND e.type=CASE n.status WHEN 'failed' THEN 'WORKER_FAILED' ELSE 'WORKER_COMPLETED' END
                         AND json_extract(e.payload_json,'$.assignment_ref')=c.assignment_id
                         AND json_extract(e.payload_json,'$.attempt_id')=c.attempt_id
                         AND json_extract(e.payload_json,'$.result.report_ref')=json_extract(n.result_json,'$.report_ref'))
                       AND EXISTS(SELECT 1 FROM runtime_requests r WHERE r.task_id=c.task_id AND r.actor=c.channel_id
                         AND r.operation='result_submit' AND json_extract(r.result_json,'$.assignment_ref')=c.assignment_id
                         AND json_extract(r.result_json,'$.report_ref')=json_extract(n.result_json,'$.report_ref')
                         AND json_extract(r.result_json,'$.outcome')='recorded')",
                    (channel, session, owner.epoch, &owner.owner, cortex_core::now()), |row| Ok((row.get(0)?, row.get(1)?)),
                ).optional()?;
                let Some((task, assignment)) = accepted else {
                    return Ok(false);
                };
                if let Some(expected) = worktree {
                    let checkout = cortex_core::workspace::worktrees::resolve_for_assignment_on(
                        db, store.key(), &task, &owner, Some(&assignment),
                    )?;
                    return Ok(checkout.path() == root
                        && checkout.worktree.as_ref().map(|tree| &tree.id) == Some(&expected));
                }
                Ok(true)
            })).map_err(engine_error)?).await.map_err(engine_error)
        })
    }
    fn decide<'a>(
        &'a self,
        session: &'a str,
        request_id: &'a Value,
        generation: u64,
        request: &'a Value,
    ) -> FutureResult<'a, PermissionDecision> {
        Box::pin(async move {
            self.activity
                .store(true, std::sync::atomic::Ordering::SeqCst);
            use cortex_engine::permission::{self, Action};
            let c = self.credential.clone();
            let expected_session = session.to_owned();
            let session = session.to_owned();
            let id = request_id.clone();
            let decided_id = request_id.clone();
            let tool = permission::tool_name(request).map(str::to_owned);
            let kind = permission::tool_kind(request).map(str::to_owned);
            let (owned, root, engine) = (request.clone(), self.root.clone(), self.engine);
            let gateway_writes_only = self.worktree.is_some() || self.shared_file_proposal;
            let mcp_servers = self.mcp_servers.lock().unwrap().clone();
            let incoming = receive(self.executor.write_channel_receipt(c, move |db, c, i| {
                if i.session.as_deref()!=Some(&session) {return Err(CoreError::Refused("session_mismatch"));}
                let mut q=db.prepare("SELECT session_id FROM acp_host_sessions WHERE task_id=?
                    AND json_extract(client_info,'$.name')='cortex-rust-acp'")?;
                let sessions=q.query_map([&i.task],|r|r.get::<_,String>(0))?.collect::<Result<Vec<_>,_>>()?;
                if sessions.len()>1 {return Err(CoreError::Refused("incoming_session_binding_conflict"));}
                let access=cortex_core::access::current(db,&i.task)?;
                // A channel-bound tool (the Cortex gateway or an attached external server,
                // both re-checking the channel and operation inside the call) is allowed by
                // the access mode alone. It is the bulk of all requests, so its request and
                // allowance are one record, written in this one transaction with the channel,
                // session and access mode it was decided under. Every other request keeps
                // its request record here and its decision record once decided.
                if let Some(option) = auto_channel_allow(&owned, i, &access, engine, &root, &mcp_servers) {
                    lifecycle::event_tx(db,&i.task,"NATIVE_PERMISSION_AUTO_ALLOWED",
                        json!({"channel_id":c.channel_id,"session":session,"request_id":id,"turn_generation":generation,
                            "tool":tool,"kind":kind,"outcome":{"outcome":"selected","optionId":option},
                            "rule":"channel_mcp","decider":format!("mode:{access}")}))?;
                    return Ok(Err(option));
                }
                lifecycle::event_tx(db,&i.task,"NATIVE_PERMISSION_REQUESTED",
                    json!({"channel_id":c.channel_id,"session":session,"request_id":id,"turn_generation":generation,
                        "tool":tool,"kind":kind}))?;
                let ru = lifecycle::domain::task_language_tx(db, &i.task)? == "ru";
                Ok(Ok((sessions.into_iter().next(),access,ru)))
            }).map_err(engine_error)?).await.map_err(engine_error)?;
            let (incoming, access, ru) = match incoming {
                Ok(pending) => pending,
                Err(option) => return Ok(PermissionDecision::Selected(option)),
            };
            let i = self.check(true).await?;
            let read_only = crate::native_engine_policy::read_only(&i);
            let class =
                |p: &std::path::Path| crate::native_engine_policy::path_class(&self.root, p);
            let home = std::env::var_os("HOME")
                .map(std::path::PathBuf::from)
                .filter(|h| h.is_absolute());
            let mcp_servers = self.mcp_servers.lock().unwrap().clone();
            let mut verdict = permission::classify(
                request,
                &permission::Facts {
                    access: &access,
                    read_only,
                    consultant: matches!(
                        i.profile.as_deref(),
                        Some("worker-senior-consultant" | "senior-consultant")
                    ),
                    root: &self.root,
                    home: home.as_deref(),
                    mcp_servers: &mcp_servers,
                    class: &class,
                },
            );
            let refuse = || match permission::reject_option(request) {
                Some(option) => PermissionDecision::Selected(option),
                _ => PermissionDecision::Cancelled,
            };
            // Who decided: the owner on a card, the access mode for an allowance,
            // the runtime for a policy refusal or a card nobody could answer.
            let mut decider = "runtime".to_owned();
            let mut owner_outcome: Option<(&str, String, Value)> = None;
            let mut repeated_denial = false;
            let fingerprint = permission::fingerprint(request);
            if gateway_writes_only && verdict.rule != "native_project_search" {
                verdict.action = Action::Refuse;
                verdict.rule = if self.shared_file_proposal {
                    "shared_file_proposal_only"
                } else {
                    "worktree_native_effect_unavailable"
                };
            }
            let decision = match verdict.action {
                Action::Allow => {
                    decider = format!("mode:{access}");
                    permission::allow_option(request)
                        .map(PermissionDecision::Selected)
                        .unwrap_or_else(refuse)
                }
                Action::Refuse => refuse(),
                Action::Ask { .. } => 'ask: {
                    // An identical request open now waits for that card's answer; one
                    // the owner already denied is refused again without a card.
                    let open = loop {
                        match self.owner_requests.claim(&fingerprint) {
                            Claim::Denied => break None,
                            Claim::Open => {
                                tokio::time::sleep(std::time::Duration::from_millis(100)).await
                            }
                            Claim::Owned(open) => break Some(open),
                        }
                    };
                    let Some(_open) = open else {
                        repeated_denial = true;
                        self.turn_guard.permission_auto_denied();
                        break 'ask refuse();
                    };
                    // The card names role, operation, path and reason and offers only
                    // Allow once / Deny: on the incoming ACP client, or as an owner
                    // decision of a Workspace task. The engine's request waits for it.
                    let who = i.profile.clone().unwrap_or_else(|| i.role.clone());
                    let card = permission::owner_card(request, &who, verdict.rule, ru);
                    let details = crate::native_owner_decisions::details(
                        request,
                        &who,
                        verdict.rule,
                        &access,
                        // Workspace chrome stays English; `ru` only shapes the ACP client card.
                        false,
                    );
                    let request_ref = format!(
                        "{}#{}",
                        request["toolCall"]["toolCallId"].as_str().unwrap_or(""),
                        request_id
                    );
                    let provider = self.permissions.clone();
                    match crate::native_owner_decisions::ask(
                        &self.executor,
                        &self.credential,
                        provider,
                        incoming,
                        &request_ref,
                        &card,
                        details,
                    )
                    .await
                    .map_err(engine_error)?
                    {
                        crate::native_owner_decisions::Owner::Allowed => {
                            decider = "owner".to_owned();
                            owner_outcome = Some(("allow_once", request_ref, card.clone()));
                            permission::allow_option(&card)
                                .map(PermissionDecision::Selected)
                                .unwrap_or_else(refuse)
                        }
                        crate::native_owner_decisions::Owner::Denied => {
                            decider = "owner".to_owned();
                            self.owner_requests.denied(&fingerprint);
                            owner_outcome = Some(("reject_once", request_ref, card.clone()));
                            refuse()
                        }
                        crate::native_owner_decisions::Owner::Withdrawn(reason) => {
                            decider = format!("withdrawn:{reason}");
                            owner_outcome = Some(("cancelled", request_ref, card.clone()));
                            PermissionDecision::Cancelled
                        }
                        crate::native_owner_decisions::Owner::Unavailable => {
                            decider = "no_owner_client".to_owned();
                            refuse()
                        }
                    }
                }
            };
            let rule = if repeated_denial {
                "repeated_after_owner_deny"
            } else {
                verdict.rule
            };
            let tool = permission::tool_name(request).map(str::to_owned);

            // Late responses cannot authorize a revoked/paused/replaced channel.
            let checked = self.check(true).await?;
            if checked != i || checked.session.as_deref() != Some(expected_session.as_str()) {
                return Err(Error::Forbidden);
            }
            let c = self.credential.clone();
            let cancelled = matches!(&decision, PermissionDecision::Cancelled);
            let outcome = match &decision {
                PermissionDecision::Cancelled => json!({"outcome":"cancelled"}),
                PermissionDecision::Selected(id) => json!({"outcome":"selected","optionId":id}),
            };
            let task = c.display_task().to_owned();
            receive(self.executor.publish_permission_receipt(task, move |store| {
                let kind = if cancelled {
                    "NATIVE_PERMISSION_CANCELLED"
                } else {
                    "NATIVE_PERMISSION_DECIDED"
                };
                let payload = json!({
                    "channel_id":c.channel_id,"request_id":decided_id,"outcome":outcome,
                    "turn_generation":generation,"rule":rule,"decider":decider
                });
                let receipt = owner_outcome.as_ref().map(|(host_outcome, reference, card)| {
                    (*host_outcome, reference.as_str(), card["toolCall"]["title"].as_str().unwrap_or(""))
                });
                if let Some((host_outcome, reference, subject)) = receipt.filter(|_| !repeated_denial) {
                    if store.commit_worker_permission_receipt(cortex_core::store::PermissionReceipt {
                        credential: &c,
                        identity: &checked,
                        access: &access,
                        reference,
                        subject,
                        host_outcome,
                        cancelled,
                        decision: &payload,
                    })? {
                        return Ok(());
                    }
                }
                store.write(|db| {
                    let i = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
                    if i.session.as_deref() != Some(expected_session.as_str()) {
                        return Err(CoreError::Refused("session_mismatch"));
                    }
                    if i.task != c.display_task() || i != checked {
                        return Err(CoreError::Refused("channel_identity_changed"));
                    }
                    if cortex_core::access::current(db, &i.task)? != access {
                        return Err(CoreError::Refused("access_mode_changed"));
                    }
                    if repeated_denial {
                        lifecycle::event_tx(db, &i.task, "NATIVE_PERMISSION_AUTO_DENIED", json!({
                            "channel_id":c.channel_id,"session":expected_session,"request_id":decided_id,
                            "turn_generation":generation,"tool":tool,"reason":"repeated_after_owner_deny",
                            "rule":rule,"decider":decider
                        }))?;
                    }
                    lifecycle::event_tx(db, &i.task, kind, payload)?;
                    if let Some((host_outcome, reference, subject)) = receipt {
                        cortex_core::permission_decisions::receipt_tx(
                            db, &i.task, &i.attempt, reference, subject, host_outcome,
                        )?;
                    }
                    Ok(())
                })
            }).map_err(engine_error)?).await.map_err(engine_error)?;
            Ok(decision)
        })
    }
}
mod assignment_requirements;

fn tool_supported(name: &str) -> bool {
    use lifecycle::shared_conflict as conflict;
    matches!(
        name,
        conflict::ASSIGN
            | conflict::READ
            | conflict::SUBMIT
            | "read_skill"
            | "list_project_skills"
            | "read_batch"
            | "audit_predecessor_check"
            | "ask_question"
            | "user_question_request"
            | "owner_decision_retry"
            | "worker_question_resolve"
            | channels::TECHNICAL_RECOVERY_TOOL
            | "handoff_retry"
            | "answer_submit"
            | "result_submit"
            | "plan_submit"
            | "start_review"
            | "start_verification"
            | "steer_plan"
            | "steer_worker"
            | "steer_worker_stop"
            | "list_route_options"
            | "synthesis_submit"
            | "verification_submit"
            | "replan_request"
            | "scope_request"
            | "escalation_request"
            | "command_wait"
            | "external_job_wait"
            | waits::dependency::REQUEST
            | waits::dependency::CHECKPOINT
            | waits::dependency::RESOLVE
            | cortex_core::workspace::worktrees::assignments::READ_DEPENDENCY_FILE
            | cortex_core::scheduler::policy::SHARED_FILE_COORDINATION
    ) || name == crate::native_related::TOOL
        || crate::native_task_proposals::supports(name)
        || name == crate::native_release_verification::TOOL
        || name == crate::native_route_request::TOOL
        || crate::native_documents::supports(name)
        || crate::native_access::supports(name)
        || crate::native_sprint_plan::supports(name)
        || crate::native_sprint_revision::supports(name)
        || crate::native_sources::supports(name)
        || crate::native_project::supports(name)
        || crate::native_project_ops::supports(name)
        || crate::native_context_tools::supports(name)
        || crate::native_commands::supports(name)
}
impl GatewayCore for CorePolicy {
    fn supports(&self, name: &str) -> bool {
        tool_supported(name)
    }
    fn supports_channel(&self, channel: &Channel, name: &str) -> bool {
        crate::native_instructions::supports(channel.stage.as_deref(), name)
    }
    fn independent_read(&self, name: &str, arguments: &Value) -> bool {
        independent_read_at(&self.root, name, arguments)
    }
    fn authenticate<'a>(&'a self, credentials: &'a Credentials) -> FutureResult<'a, Channel> {
        Box::pin(async move {
            if credentials.project != self.logical
                || credentials.channel_id != self.credential.channel_id
                || credentials.secret() != self.credential.secret()
            {
                return Err(Error::Forbidden);
            }
            // Discovery during session/new is allowed; calls require ready below.
            self.check(false).await.map(|i| view(&i))
        })
    }
    fn call_rejected(&self, name: &str, arguments: &Value, code: &str) {
        let key = crate::native_turn_guard::call_key(name, arguments);
        self.turn_guard
            .finish(name, key, crate::native_turn_guard::Outcome::Refused(code));
    }
    fn schema_refusal<'a>(
        &'a self,
        channel: &'a Channel,
        name: &'a str,
        arguments: &'a Value,
        error: Error,
    ) -> FutureResult<'a, Value> {
        Box::pin(async move {
            if name == "plan_submit" && arguments["plan"].get("missing_piece").is_some() {
                let code = match &error {
                    Error::InvalidField { field, .. }
                        if field == "arguments.plan.missing_piece" =>
                    {
                        Some("invalid_plan_missing_piece")
                    }
                    Error::InvalidField { field, .. }
                        if field == "arguments.plan.deliverable"
                            && arguments["plan"]
                                .get("deliverable")
                                .is_none_or(|value| value == "changes") =>
                    {
                        Some("plan_missing_piece_unexpected")
                    }
                    _ => None,
                };
                if let Some(code) = code {
                    let i = self.identity(true).await?;
                    if !same(&i, channel) {
                        return Err(Error::Refused("channel_identity_changed"));
                    }
                    return Ok(crate::native_tool_errors::reply(code));
                }
            }
            if !matches!(
                &error,
                Error::InvalidField { field, reason: "array_length" } if field == "arguments.plan.outcomes"
            ) || !matches!(name, "steer_plan" | "plan_submit")
            {
                return Err(error);
            }
            let proposed = arguments["plan"]["outcomes"].as_array().map_or(0, Vec::len);
            if proposed <= lifecycle::plan::MAX_OUTCOMES {
                return Err(error);
            }
            let i = self.identity(true).await?;
            if !same(&i, channel) {
                return Err(Error::Refused("channel_identity_changed"));
            }
            let c = self.credential.clone();
            let expected = channel.clone();
            let source = arguments["source_request"].as_str().map(str::to_owned);
            let existing = receive(
                self.executor
                    .write_channel_receipt(c, move |db, c, current| {
                        if !same(current, &expected) {
                            return Err(CoreError::Refused("channel_identity_changed"));
                        }
                        if let Some(source) = &source {
                            lifecycle::steering::record_amendment_refusal_tx(
                                db,
                                current,
                                &c.channel_id,
                                source,
                                "plan_outcome_limit",
                            )?;
                        }
                        Ok(lifecycle::plan::task_outcomes(db, &current.task)?
                            .map_or(0, |items| items.len()))
                    })
                    .map_err(tool_error)?,
            )
            .await
            .map_err(tool_error)?;
            crate::native_tool_errors::outcome(
                lifecycle::plan::check_outcome_limit(existing, proposed).map(|()| Value::Null),
            )
        })
    }

    fn execute<'a>(
        &'a self,
        credentials: &'a Credentials,
        channel: &'a Channel,
        name: &'a str,
        arguments: Value,
        _request_id: Value,
    ) -> FutureResult<'a, Value> {
        // Enforcement is unchanged; a non-authority failure after channel
        // authentication is reported as a structured, correctable tool error.
        Box::pin(async move {
            self.activity
                .store(true, std::sync::atomic::Ordering::SeqCst);
            // A turn that keeps repeating a refused call, re-reads an unchanged result or
            // calls tools without end is ended (see `native_turn_guard`).
            let key = crate::native_turn_guard::call_key(name, &arguments);
            let in_flight = match self.turn_guard.enter(name) {
                Ok(call) => call,
                Err(code) => return Ok(crate::native_tool_errors::reply(code)),
            };
            let mut result = self
                .dispatch_call(credentials, channel, name, arguments.clone(), false)
                .await;
            // `command_status` of a live command waits server-side (up to 10 s, or
            // until it settles) so a model does not spin on identical answers.
            if name == "command_status" {
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
                while tokio::time::Instant::now() < deadline
                    && matches!(&result, Ok(v) if v["isError"] != true
                        && v["structuredContent"]["settled"] != true
                        && matches!(v["structuredContent"]["state"].as_str(), Some("running" | "settling")))
                {
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    result = self
                        .dispatch_call(credentials, channel, name, arguments.clone(), false)
                        .await;
                }
            }
            if let Ok(value) = &result {
                let guard = crate::native_command_credential::PublicationGuard::load(&self.root)
                    .map_err(tool_error)?;
                if guard.check(value).is_err() {
                    result = Ok(
                        json!({"isError":true,"content":[{"type":"text","text":"The response was withheld by the credential check. Check the recorded operation before retrying."}],"structuredContent":{"code":"credential_response_withheld"}}),
                    );
                }
            }
            {
                use crate::native_turn_guard::Outcome;
                // A refused or failed call is an observed failure of this attempt for a
                // later capability blocker (`capability_claim`).
                if name != "result_submit" && !matches!(&result, Ok(v) if v["isError"] != true) {
                    crate::native_results::note_tool_refusal(&credentials.channel_id);
                }
                match &result {
                    Ok(v) if v["isError"] == true => {
                        let code = v["structuredContent"]["code"]
                            .as_str()
                            .or_else(|| v["structuredContent"]["error"].as_str())
                            .unwrap_or("tool_error");
                        let key = crate::native_turn_guard::refusal_key(name, &arguments, v, key);
                        in_flight.finish(name, key, Outcome::Refused(code));
                    }
                    Ok(v) => in_flight.finish(name, key, Outcome::Result(v)),
                    Err(error) => {
                        let code = format!("{error:?}");
                        in_flight.finish(name, key, Outcome::Refused(&code));
                    }
                }
            }
            // result_submit keeps its own classification (native_results::correctable):
            // its other refusals stay named refusals, never a retryable tool error.
            if result.is_ok() && name == "steer_worker" {
                self.guidance_changed.notify_waiters();
            }
            let mut finished = if name == "result_submit" {
                result
            } else {
                crate::native_tool_errors::finish(result)
            };
            if let Ok(reply) = &mut finished {
                let epoch = if crate::native_round_trips::RoundTrips::wants_epoch(name, &arguments)
                {
                    self.context_epoch().await
                } else {
                    None
                };
                self.round_trips.annotate(
                    name,
                    &arguments,
                    reply,
                    epoch.as_deref(),
                    &cortex_core::now(),
                );
            }
            // Observe the final, credential-checked response. A partial batch can
            // contain successful members even when its top-level isError is true.
            if let (Some(session), Ok(reply)) = (self.display_session.get(), &finished) {
                crate::native_activity::record_project_reads(
                    &self.executor,
                    &self.credential,
                    session,
                    self.engine,
                    name,
                    reply,
                )
                .await;
            }
            // A read tells what required reading remains before result_submit.
            if crate::native_required_progress::carries(name) {
                if let Ok(reply) = &finished {
                    if reply["isError"] != true {
                        let mut reply = reply.clone();
                        if let Some(progress) = self.required_progress(channel).await {
                            crate::native_required_progress::attach(&mut reply, progress);
                        }
                        return Ok(reply);
                    }
                }
            }
            finished
        })
    }
}
impl CorePolicy {
    /// The identity of the model's current context stretch on this channel: attempt, engine
    /// session and the context generations (compactions) recorded for that session. `None`
    /// when it cannot be read; nothing is then shortened.
    async fn context_epoch(&self) -> Option<String> {
        let i = self.identity(true).await.ok()?;
        let session = format!(
            "native:{}:{}",
            i.attempt,
            i.session.as_deref().unwrap_or("")
        );
        let key = session.clone();
        let generations: i64 = receive(
            self.executor
                .read_store(move |store| store.session_context_generations(&key))
                .ok()?,
        )
        .await
        .ok()?;
        Some(format!("{session}#{generations}"))
    }
    /// The advisory `required_progress` of this attempt; `None` when it owes no required
    /// reading or the counters cannot be computed (the read reply is then unchanged).
    async fn required_progress(&self, expected: &Channel) -> Option<Value> {
        let (c, expected) = (self.credential.clone(), expected.clone());
        let computed = self
            .executor
            .tool_read(c, move |store, credential, i| {
                if !same(i, &expected) {
                    return Ok(None);
                }
                crate::native_required_progress::compute(store, credential, i)
            })
            .ok()?;
        receive(computed).await.ok().flatten()
    }
}
impl CorePolicy {
    async fn steer_worker_stop(&self, channel: &Channel, args: Value) -> CoreResult<Value> {
        let executor = self.executor.clone();
        let credential = self.credential.clone();
        let expected = channel.clone();
        let stops = self.worker_stops.clone();
        // Keep ownership across an interrupted MCP call: once the fence commits,
        // disconnecting the coordinator cannot prevent delivery of the stop signal.
        tokio::spawn(async move {
            let assignment = args["assignment_ref"].as_str().unwrap_or_default();
            let handle = stops.lock().await.get(assignment).cloned();
            let live = handle.as_ref().is_some_and(|(_, done)| !*done.borrow());
            let mut receipt = receive(executor.write(move |db| {
                let i = channels::authenticate(db, &credential.channel_id, credential.secret(), true)?;
                if !same(&i, &expected) {
                    return Err(CoreError::Refused("channel_identity_changed"));
                }
                lifecycle::steering::stop_worker_tx(db, &i, &credential.channel_id, &args, live)
            })?).await?;
            // An identical retry observes the old stop; a replacement never
            // inherits the signal. Retries cannot admit a second stop.
            if let Some((cancel, mut done)) = handle {
                cancel.send_replace(true);
                let _ = tokio::time::timeout(Duration::from_secs(12), done.wait_for(|done| *done)).await;
            }
            let attempt = receipt["attempt"].clone();
            let worker_channel = receipt.as_object_mut().expect("stop receipt").remove("worker_channel");
            let settled = receive(executor.read(move |db| {
                Ok(db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM delegation_provisioning p JOIN capacity_reservations r
                       ON r.attempt_id=p.attempt_id AND r.task_id=p.task_id
                     WHERE p.channel_id=? AND p.attempt_id=? AND p.status='terminated' AND r.state='released')",
                    (worker_channel.as_ref().and_then(Value::as_str), attempt.as_str()), |row| row.get::<_, bool>(0),
                )?)
            })?).await?;
            receipt["settled"] = json!(settled);
            Ok(receipt)
        }).await.map_err(|_| CoreError::Refused("active_worker_stop_outcome_unknown"))?
    }

    /// Channel authentication that keeps the precise refusal code.
    async fn identity(&self, ready: bool) -> cortex_engine::Result<Identity> {
        let c = self.credential.clone();
        if let Some(expected) = self.worktree.clone() {
            let owner = self.owner.clone();
            let root = self.root.clone();
            return receive(
                self.executor
                    .read_store(move |store| {
                        store.read(|db| {
                            let i = channels::authenticate(db, &c.channel_id, c.secret(), ready)?;
                            let current =
                                cortex_core::workspace::worktrees::resolve_for_assignment_on(
                                    db,
                                    store.key(),
                                    &i.task,
                                    &owner,
                                    i.assignment.as_deref(),
                                )?;
                            if current.path() != root
                                || current.worktree.as_ref().map(|w| &w.id) != Some(&expected)
                            {
                                return Err(CoreError::Refused("worktree_binding_invalid"));
                            }
                            Ok(i)
                        })
                    })
                    .map_err(tool_error)?,
            )
            .await
            .map_err(tool_error);
        }
        receive(
            self.executor
                .read(move |db| channels::authenticate(db, &c.channel_id, c.secret(), ready))
                .map_err(tool_error)?,
        )
        .await
        .map_err(tool_error)
    }
    async fn record_skill_delivery(
        &self,
        channel: &Channel,
        actions: Vec<crate::native_skill_receipts::Delivery>,
    ) -> cortex_engine::Result<()> {
        if actions.is_empty() {
            return Ok(());
        }
        let i = self.identity(true).await?;
        if !same(&i, channel) {
            return Err(Error::Refused("channel_identity_changed"));
        }
        let c = self.credential.clone();
        receive(
            self.executor
                .write_channel_receipt(c, move |db, credential, current| {
                    if current != &i {
                        return Err(CoreError::Refused("channel_identity_changed"));
                    }
                    crate::native_skill_receipts::record(db, credential, current, actions)
                })
                .map_err(tool_error)?,
        )
        .await
        .map_err(tool_error)
    }

    async fn observe_project_read(
        &self,
        expected: &Channel,
        args: &Value,
    ) -> cortex_engine::Result<Option<crate::native_project::ProjectRead>> {
        use crate::native_project::{PreparedRead, ProjectRead};

        let Some(path) = args["path"].as_str() else {
            return Ok(None);
        };
        if path == "."
            || crate::native_project::safe(path).is_err()
            || crate::native_project::protected(&self.root, path).is_some()
        {
            return Ok(None);
        }
        let path = path.to_owned();
        let (c, expected) = (self.credential.clone(), expected.clone());
        let (root, worktree) = (self.root.clone(), self.worktree.clone());
        let (authority, root, binding, folder) = receive(
            self.executor
                .read_store(move |store| {
                    let i = store
                        .read(|db| channels::authenticate(db, &c.channel_id, c.secret(), true))?;
                    if !same(&i, &expected) {
                        return Err(CoreError::Refused("channel_identity_changed"));
                    }
                    let Some(worktree) = worktree else {
                        let root = store.key().checkout_root().to_owned();
                        let folder = crate::native_project::open_project_root(&root)?;
                        return Ok((i, root, None, folder));
                    };
                    let binding = crate::native_project::checkout_binding(store, &i)?
                        .ok_or(CoreError::Refused("worktree_binding_invalid"))?;
                    if binding["root"].as_str().map(std::path::Path::new) != Some(root.as_path())
                        || binding["id"].as_str() != Some(worktree.as_str())
                    {
                        return Err(CoreError::Refused("worktree_binding_invalid"));
                    }
                    let folder = crate::native_project::open_project_root(&root)?;
                    Ok((i, root, Some(binding), folder))
                })
                .map_err(tool_error)?,
        )
        .await
        .map_err(tool_error)?;
        let io_root = root.clone();
        let io_path = path.clone();
        #[cfg(feature = "test-observations")]
        let observer = self.project_read_observer.clone();
        let file = tokio::task::spawn_blocking(move || {
            #[cfg(feature = "test-observations")]
            if let Some(observer) = observer {
                observer(&io_path);
            }
            PreparedRead::capture(&io_root, &folder, &io_path)
        })
        .await
        .map_err(|_| Error::Refused("project_read_interrupted"))?;
        Ok(match file {
            Ok(None) => None,
            Ok(Some(file)) => Some(ProjectRead {
                authority,
                root,
                path,
                binding,
                file: Ok(file),
            }),
            Err(error) => Some(ProjectRead {
                authority,
                root,
                path,
                binding,
                file: Err(error),
            }),
        })
    }

    async fn commit_project_read(
        &self,
        expected: &Channel,
        args: Value,
        batched: bool,
        observed: crate::native_project::ProjectRead,
    ) -> cortex_engine::Result<Value> {
        let (c, expected) = (self.credential.clone(), expected.clone());
        let result = receive(
            self.executor
                .tool_read(c, move |store, credential, i| {
                    if !same(i, &expected) {
                        return Err(CoreError::Refused("channel_identity_changed"));
                    }
                    observed.deliver(store, i, credential, &args, batched)
                })
                .map_err(tool_error)?,
        )
        .await
        .map_err(tool_error)?;
        Ok(match result {
            Ok(value) => crate::native_tool_errors::enrich(value),
            Err(error) => crate::native_tool_errors::reply(error.code()),
        })
    }

    /// Run adjacent independent observations together. Writer-only members and
    /// multiple pages of the same file or report keep their receipt ordering.
    fn batch_group(calls: &[Value]) -> usize {
        const CONCURRENCY: usize = 3;
        let mut paths = std::collections::BTreeSet::new();
        let mut reports = std::collections::BTreeSet::new();
        let mut count = 0;
        for call in calls.iter().take(CONCURRENCY) {
            let independent = match call["tool"].as_str() {
                Some("project_read") => call["arguments"]["path"].as_str().is_some_and(|path| {
                    path != "." && crate::native_project::safe(path).is_ok() && paths.insert(path)
                }),
                Some("read_report") => call["arguments"]["report_id"]
                    .as_str()
                    .is_some_and(|id| reports.insert(id)),
                Some(
                    "read_draft" | "list_reports" | "tools_discover" | "list_route_options"
                    | "read_skill",
                ) => true,
                Some("read_capsule") => call["arguments"]["review_coverage"] == true,
                _ => false,
            };
            if !independent {
                break;
            }
            count += 1;
        }
        count.max(1)
    }

    /// Preflight the whole batch, then dispatch each item with current authority.
    async fn batch(
        &self,
        credentials: &Credentials,
        channel: &Channel,
        arguments: Value,
    ) -> cortex_engine::Result<Value> {
        use crate::native_skill_receipts::{body_metadata, output_page, Delivery};
        use crate::native_tool_errors::{item_error, reply_at};
        let offered = cortex_engine::schema::catalogue(
            &channel.role,
            channel.profile.as_deref(),
            channel.stage.as_deref(),
        )?
        .into_iter()
        .filter(|t| {
            let n = t["name"].as_str().unwrap_or("");
            self.supports(n) && self.supports_channel(channel, n)
        })
        .collect::<Vec<_>>();
        if let Err((code, field, member)) = crate::native_batch::preflight(&offered, &arguments) {
            return Ok(match member {
                Some((tool, reason)) => {
                    crate::native_tool_errors::batch_member_arguments(&field, tool, reason)
                }
                None => reply_at(code, &field),
            });
        }
        let calls = arguments["calls"].as_array().cloned().unwrap_or_default();
        let started = std::time::Instant::now();
        let (mut results, mut executed) = (Vec::new(), 0usize);
        let mut skill_deliveries = Vec::new();
        let mut replies = Vec::new().into_iter();
        for (index, call) in calls.iter().enumerate() {
            if replies.len() == 0 {
                let remaining = &calls[index..];
                let group = &remaining[..Self::batch_group(remaining)];
                replies = futures::future::try_join_all(group.iter().map(|call| async move {
                    let tool = call["tool"].as_str().unwrap_or_default();
                    if started.elapsed() >= crate::native_batch::ADMISSION {
                        return Ok(None);
                    }
                    // Authority loss withholds every body, including completed siblings.
                    let i = self.identity(true).await?;
                    if !same(&i, channel) {
                        return Err(Error::Refused("channel_identity_changed"));
                    }
                    let reply = if tool == "project_read" {
                        match self.observe_project_read(channel, &call["arguments"]).await {
                            Ok(read) => BatchMember::ProjectRead(read),
                            Err(error) => {
                                BatchMember::Reply(crate::native_tool_errors::finish(Err(error))?)
                            }
                        }
                    } else {
                        // Box the recursive dispatch: a direct dispatch can enter batch.
                        BatchMember::Reply(crate::native_tool_errors::finish(
                            Box::pin(self.dispatch_call(
                                credentials,
                                channel,
                                tool,
                                call["arguments"].clone(),
                                true,
                            ))
                            .await,
                        )?)
                    };
                    let i = self.identity(true).await?;
                    if !same(&i, channel) {
                        return Err(Error::Refused("channel_identity_changed"));
                    }
                    Ok(Some(reply))
                }))
                .await?
                .into_iter();
            }
            let id = &call["id"];
            let tool = call["tool"].as_str().unwrap_or_default().to_owned();
            let Some(reply) = replies.next().expect("one outcome per batch member") else {
                results.push(json!({"id":id,"tool":tool,"status":"not_run","reason":"batch_budget_exhausted"}));
                continue;
            };
            let reply = match reply {
                BatchMember::Reply(reply) => reply,
                BatchMember::ProjectRead(observed) => {
                    // Publish coverage in request order for precisely the returned page.
                    let arguments = call["arguments"].clone();
                    let reply = match observed {
                        Some(read) => {
                            self.commit_project_read(channel, arguments, true, read)
                                .await
                        }
                        None => {
                            Box::pin(self.dispatch_call(
                                credentials,
                                channel,
                                &tool,
                                arguments,
                                true,
                            ))
                            .await
                        }
                    };
                    let reply = crate::native_tool_errors::finish(reply)?;
                    if !same(&self.identity(true).await?, channel) {
                        return Err(Error::Refused("channel_identity_changed"));
                    }
                    reply
                }
            };
            executed += 1;
            let mut item = json!({"id":id,"tool":tool});
            if reply["isError"] == true {
                item["status"] = json!("error");
                item["error"] = item_error(&reply);
            } else if reply["structuredContent"]["image_deferred"] == true {
                item["status"] = json!("deferred");
                item["reason"] = json!("image_requires_individual_read");
                item["hint"] = json!(format!(
                    "Call {tool} individually with the same arguments to receive the image."
                ));
                item["result"] = reply["structuredContent"].clone();
            } else {
                let mut data = reply["structuredContent"].clone();
                let skill = (tool == "read_skill")
                    .then(|| body_metadata(&data))
                    .flatten();
                let mut bytes = serde_json::to_vec(&data)
                    .map_err(CoreError::from)
                    .map_err(tool_error)?;
                if bytes.len() <= crate::native_batch::ITEM_BYTES {
                    if let Some(skill) = skill {
                        skill_deliveries.push(Delivery::Inline(skill));
                    } else if tool == "read_large_output" {
                        skill_deliveries.extend(output_page(&data));
                    }
                    item["status"] = json!("ok");
                    item["result"] = data;
                } else if tool == "read_large_output"
                    || bytes.len() > crate::native_batch::RETAINED_ITEM_BYTES
                {
                    // The retained-output reader fits its own page. Only native results
                    // within the retained-item bound may be spilled.
                    item["status"] = json!("error");
                    item["error"] = crate::native_tool_errors::reply("result_too_large")
                        ["structuredContent"]
                        .clone();
                } else {
                    // A deferred project read didn't persist the proposed coverage.
                    // Keep the page, but don't advertise an overwrite precondition.
                    if let Some(fields) = data.as_object_mut().filter(|_| tool == "project_read") {
                        fields.remove("read_coverage_complete");
                        fields.remove("full_content_sha256");
                        bytes = serde_json::to_vec(&data)
                            .map_err(CoreError::from)
                            .map_err(tool_error)?;
                    }
                    // A deferred context or capsule keeps the plan outcomes inline: the coordinator
                    // needs them to replan, and the deferred body may not fit any batch item.
                    let outcomes = matches!(tool.as_str(), "task_get_context" | "read_capsule")
                        .then(|| crate::native_context_tools::plan_outcomes(&data));
                    let c = self.credential.clone();
                    let expected = channel.clone();
                    let retain_skill = skill.is_some();
                    let deferred = receive(
                        self.executor
                            .tool_read(c, move |store, credential, i| {
                                if !same(i, &expected) {
                                    return Err(CoreError::Refused("channel_identity_changed"));
                                }
                                crate::native_commands::retain_tool_json(
                                    store,
                                    i,
                                    credential,
                                    &bytes,
                                    retain_skill,
                                )
                            })
                            .map_err(tool_error)?,
                    )
                    .await
                    .map_err(tool_error)?;
                    item["status"] = json!("deferred");
                    item["large_output_id"] = deferred["large_output_id"].clone();
                    item["byte_count"] = deferred["byte_count"].clone();
                    item["result_sha256"] = deferred["result_sha256"].clone();
                    if let Some(skill) = skill {
                        skill_deliveries.push(Delivery::Deferred {
                            skill,
                            output: item.clone(),
                        });
                    }
                    if let Some(outcomes) = outcomes {
                        crate::native_context_tools::merge(&mut item, outcomes);
                    }
                }
            }
            results.push(item);
        }
        // A deferred item ran: fetch retained output by id, or read an image directly.
        // Only an item error or an item that did not run makes the MCP result an error.
        let complete = results
            .iter()
            .all(|r| r["status"] == "ok" || r["status"] == "deferred");
        let returned = results.iter().filter(|r| r["status"] == "ok").count();
        let deferred = results.iter().filter(|r| r["status"] == "deferred").count();
        let value = json!({"outcome":if complete {"complete"} else {"incomplete"},"results":results,
            "executed_count":executed,"returned_count":returned,"deferred_count":deferred});
        if serde_json::to_vec(&value)
            .map(|b| b.len())
            .unwrap_or(usize::MAX)
            > crate::native_batch::RESULT_BYTES
        {
            return Ok(crate::native_tool_errors::reply("result_too_large"));
        }
        self.record_skill_delivery(channel, skill_deliveries)
            .await?;
        if !same(&self.identity(true).await?, channel) {
            return Err(Error::Refused("channel_identity_changed"));
        }
        Ok(
            json!({"content":[{"type":"text","text":value.to_string()}],"structuredContent":value,"isError":!complete}),
        )
    }
    async fn command_monitor_active(&self, reference: &str) -> bool {
        self.commands
            .lock()
            .await
            .get(reference)
            .is_some_and(|command| !*command.done.borrow())
    }

    async fn dispatch_call(
        &self,
        credentials: &Credentials,
        channel: &Channel,
        name: &str,
        arguments: Value,
        batched: bool,
    ) -> cortex_engine::Result<Value> {
        struct Epoch<'a>(&'a str);
        impl Drop for Epoch<'_> {
            fn drop(&mut self) {
                crate::native_activity::bump_epoch(self.0);
            }
        }
        crate::native_activity::bump_epoch(&credentials.channel_id);
        // The call may create a question/permission/decision card: end the run again on return.
        let _epoch = Epoch(&credentials.channel_id);
        {
            if credentials.project != self.logical
                || credentials.channel_id != self.credential.channel_id
                || credentials.secret() != self.credential.secret()
            {
                return Err(Error::Forbidden);
            }
            let coverage = name == "read_capsule" && arguments["review_coverage"] == true;
            if name == "read_capsule" && arguments.get("coverage_cursor").is_some() && !coverage {
                return Err(Error::Refused("invalid_review_coverage_cursor"));
            }
            if !coverage {
                let identity = self.identity(false).await?;
                if identity.read_only
                    && identity.profile.as_deref() == Some("worker-backend-dev")
                    && !matches!(
                        name,
                        lifecycle::shared_conflict::READ
                            | lifecycle::shared_conflict::SUBMIT
                            | "result_submit"
                    )
                    && !cortex_engine::schema::active_steering_read(name)
                {
                    if let Some(assignment) = identity.assignment {
                        let task = identity.task;
                        let resolving = receive(
                            self.executor
                                .read(move |db| {
                                    Ok(lifecycle::shared_conflict::resolver_conflict(
                                        db,
                                        &task,
                                        &assignment,
                                    )?
                                    .is_some())
                                })
                                .map_err(tool_error)?,
                        )
                        .await
                        .map_err(tool_error)?;
                        if resolving {
                            return Err(Error::Refused("tool_not_offered"));
                        }
                    }
                }
            }
            if !self.supports(name) || !self.supports_channel(channel, name) {
                return Err(Error::Refused("tool_not_offered"));
            }
            if matches!(name, "command_run" | "outside_command") {
                let argv: Vec<String> = serde_json::from_value(arguments["argv"].clone())
                    .map_err(|_| Error::Refused("invalid_arguments"))?;
                let executable = argv
                    .first()
                    .and_then(|value| std::path::Path::new(value).file_name())
                    .and_then(|value| value.to_str());
                if matches!(executable, Some("curl" | "git")) {
                    let root = self.root.clone();
                    let admitted = tokio::task::spawn_blocking(move || {
                        crate::native_command_credential::admit(&root, &argv)
                    })
                    .await
                    .map_err(|_| Error::Refused("command_credential_unavailable"))?;
                    if let Err(error) = admitted {
                        return crate::native_tool_errors::outcome(Err(error));
                    }
                }
            }
            let guard = crate::native_command_credential::PublicationGuard::load(&self.root)
                .map_err(tool_error)?;
            if let Err(error) = guard.check(&arguments) {
                return crate::native_tool_errors::outcome(Err(error));
            }
            use lifecycle::shared_conflict as conflict;
            if matches!(name, conflict::ASSIGN | conflict::READ | conflict::SUBMIT) {
                let (credential, expected) = (self.credential.clone(), channel.clone());
                let name = name.to_owned();
                let result = receive(
                    self.executor
                        .publication(move |store| {
                            let authenticate = |db: &rusqlite::Connection| {
                                let i = channels::authenticate(
                                    db,
                                    &credential.channel_id,
                                    credential.secret(),
                                    true,
                                )?;
                                if !same(&i, &expected) {
                                    return Err(CoreError::Refused("channel_identity_changed"));
                                }
                                let tools = cortex_engine::schema::catalogue(
                                    &i.role,
                                    i.profile.as_deref(),
                                    i.stage.as_deref(),
                                )
                                .map_err(engine_error_to_core)?;
                                let tool = tools
                                    .iter()
                                    .find(|tool| tool["name"] == name)
                                    .ok_or(CoreError::Refused("tool_not_offered"))?;
                                cortex_engine::schema::validate(&tool["inputSchema"], &arguments)
                                    .map_err(engine_error_to_core)?;
                                Ok(i)
                            };
                            if name == conflict::READ {
                                return store.read(|db| {
                                    let i = authenticate(db)?;
                                    conflict::require_resolver(db, &i, &arguments)?;
                                    let path = arguments["path"].as_str().unwrap();
                                    crate::native_project::safe(path)?;
                                    if crate::native_project::protected(
                                        store.key().checkout_root(),
                                        path,
                                    )
                                    .is_some()
                                    {
                                        return Err(CoreError::Refused(
                                            "shared_conflict_authority",
                                        ));
                                    }
                                    cortex_core::workspace::worktrees::assignments::read_conflict(
                                        store,
                                        db,
                                        &i.task,
                                        arguments["conflict_id"].as_str().unwrap(),
                                        arguments["path"].as_str().unwrap(),
                                        arguments["side"].as_str().unwrap(),
                                        arguments["offset"].as_u64().unwrap_or(0) as usize,
                                        arguments["byte_limit"].as_u64().unwrap_or(6000) as usize,
                                    )
                                });
                            }
                            store.write(|db| {
                                let i = authenticate(db)?;
                                if name == conflict::ASSIGN {
                                    conflict::assign_tx(db, &i, &credential.channel_id, &arguments)
                                } else {
                                    conflict::submit_tx(db, &i, &credential.channel_id, &arguments)
                                }
                            })
                        })
                        .map_err(tool_error)?,
                )
                .await;
                return crate::native_tool_errors::outcome(
                    result.map(crate::native_sources::reply),
                );
            }
            if crate::native_publication_language::guarded(name) {
                let (credential, expected) = (self.credential.clone(), channel.clone());
                let (operation, args) = (name.to_owned(), arguments.clone());
                let mismatch = receive(
                    self.executor
                        .read(move |db| {
                            let i = channels::authenticate(
                                db,
                                &credential.channel_id,
                                credential.secret(),
                                true,
                            )?;
                            if !same(&i, &expected) {
                                return Err(CoreError::Refused("channel_identity_changed"));
                            }
                            crate::native_publication_language::live_mismatch(
                                db,
                                &i,
                                &credential.channel_id,
                                &operation,
                                &args,
                            )
                        })
                        .map_err(tool_error)?,
                )
                .await
                .map_err(tool_error)?;
                if let Some((language, field)) = mismatch {
                    return Ok(crate::native_publication_language::reply(language, &field));
                }
            }
            if coverage {
                let (credential, expected, root) =
                    (self.credential.clone(), channel.clone(), self.root.clone());
                let (owner, worktree) = (self.owner.clone(), self.worktree.clone());
                let cursor = arguments["coverage_cursor"].as_str().map(str::to_owned);
                let result = receive(self.executor.read_store(move |store| {
                    let (i, mut value) = store.read(|db| {
                        let i = channels::authenticate(db, &credential.channel_id, credential.secret(), true)?;
                        if !same(&i, &expected) {
                            return Err(CoreError::Refused("channel_identity_changed"));
                        }
                        if let Some(worktree) = worktree {
                            let checkout = cortex_core::workspace::worktrees::resolve_for_assignment_on(
                                db, store.key(), &i.task, &owner, i.assignment.as_deref(),
                            )?;
                            if checkout.path() != root || checkout.worktree.as_ref().map(|w| &w.id) != Some(&worktree) {
                                return Err(CoreError::Refused("worktree_binding_invalid"));
                            }
                        }
                        let value = crate::native_context_tools::review_coverage(db, &i, &root, cursor.as_deref())?;
                        Ok((i, value))
                    })?;
                    if cursor.is_none() {
                        crate::native_context_tools::review_report_preflight(
                            store, &credential, &i, &mut value,
                        )?;
                    }
                    Ok(value)
                }).map_err(tool_error)?).await;
                return crate::native_tool_errors::outcome(
                    result.map(crate::native_sources::reply),
                );
            }
            if name == "read_batch" {
                return self.batch(credentials, channel, arguments).await;
            }
            if name == "steer_worker_stop" {
                return crate::native_tool_errors::outcome(
                    self.steer_worker_stop(channel, arguments)
                        .await
                        .map(crate::native_sources::reply),
                );
            }
            if name == cortex_core::scheduler::policy::SHARED_FILE_COORDINATION {
                if arguments["path"].as_str().is_some_and(|path| {
                    crate::native_project::protected(&self.root, path).is_some()
                }) {
                    return Ok(crate::native_tool_errors::reply(
                        "invalid_shared_file_coordination",
                    ));
                }
                let (credential, expected) = (self.credential.clone(), channel.clone());
                let result = receive(
                    self.executor
                        .write(move |db| {
                            let identity = channels::authenticate(
                                db,
                                &credential.channel_id,
                                credential.secret(),
                                true,
                            )?;
                            if !same(&identity, &expected) {
                                return Err(CoreError::Refused("channel_identity_changed"));
                            }
                            cortex_core::scheduler::policy::shared_file_coordination(
                                db,
                                &identity,
                                &credential.channel_id,
                                &arguments,
                            )
                        })
                        .map_err(tool_error)?,
                )
                .await;
                return crate::native_tool_errors::outcome(
                    result.map(crate::native_sources::reply),
                );
            }
            if name == "command_wait" {
                let (c, expected) = (self.credential.clone(), channel.clone());
                let selected_reference = waits_ref(&arguments, "tool_call_ref")
                    .map_err(tool_error)?
                    .to_owned();
                let request_key = waits_ref(&arguments, "request_key")
                    .map_err(tool_error)?
                    .to_owned();
                let (task, actor, selected) = (
                    expected.task.clone(),
                    c.channel_id.clone(),
                    selected_reference.clone(),
                );
                let settled = receive(
                    self.executor
                        .read(move |db| waits::has_settled_command(db, &task, &actor, &selected))
                        .map_err(tool_error)?,
                )
                .await
                .map_err(tool_error)?;
                let reference = selected_reference.clone();
                let register = move |db: &rusqlite::Transaction<'_>,
                                     c: &Credential,
                                     i: &channels::Identity| {
                    let session = i
                        .session
                        .as_deref()
                        .ok_or(CoreError::Refused("stale_worker_authority"))?;
                    waits::request_command_tx(
                        db,
                        i,
                        &c.channel_id,
                        session,
                        &reference,
                        &request_key,
                    )
                };
                if settled {
                    let result = receive(
                        self.executor
                            .write(move |db| {
                                let i =
                                    channels::authenticate(db, &c.channel_id, c.secret(), true)?;
                                if !same(&i, &expected) {
                                    return Err(CoreError::Refused("channel_identity_changed"));
                                }
                                register(db, &c, &i)
                            })
                            .map_err(tool_error)?,
                    )
                    .await;
                    return crate::native_tool_errors::outcome(
                        result.map(crate::native_sources::reply),
                    );
                }
                let monitor_active = self.command_monitor_active(&selected_reference).await;
                let result = receive(
                    self.executor
                        .publication(move |store| {
                            let i = store.read(|db| {
                                channels::authenticate(db, &c.channel_id, c.secret(), true)
                            })?;
                            if !same(&i, &expected) {
                                return Err(CoreError::Refused("channel_identity_changed"));
                            }
                            if i.role == "worker" {
                                crate::native_command_handles::import_unobserved(
                                    store,
                                    &i.task,
                                    &c.channel_id,
                                    &selected_reference,
                                    monitor_active,
                                )?;
                            }
                            store.write(|db| register(db, &c, &i))
                        })
                        .map_err(tool_error)?,
                )
                .await;
                return crate::native_tool_errors::outcome(
                    result.map(crate::native_sources::reply),
                );
            }
            if name == cortex_core::workspace::worktrees::assignments::READ_DEPENDENCY_FILE {
                let (credential, expected) = (self.credential.clone(), channel.clone());
                let result = receive(
                    self.executor
                        .read_store(move |store| {
                            store.read(|db| {
                                let identity = channels::authenticate(
                                    db,
                                    &credential.channel_id,
                                    credential.secret(),
                                    true,
                                )?;
                                if !same(&identity, &expected) {
                                    return Err(CoreError::Refused("channel_identity_changed"));
                                }
                                crate::native_project::read_dependency_file(
                                    store, db, &identity, &arguments,
                                )
                            })
                        })
                        .map_err(tool_error)?,
                )
                .await;
                return crate::native_tool_errors::outcome(
                    result.map(crate::native_sources::reply),
                );
            }
            if name == channels::TECHNICAL_RECOVERY_TOOL {
                let (credential, expected) = (self.credential.clone(), channel.clone());
                let result = receive(
                    self.executor
                        .write(move |db| {
                            let identity = channels::authenticate(
                                db,
                                &credential.channel_id,
                                credential.secret(),
                                true,
                            )?;
                            if !same(&identity, &expected) {
                                return Err(CoreError::Refused("channel_identity_changed"));
                            }
                            if arguments["decision"] == "ask_owner"
                                && arguments["question"].is_object()
                            {
                                let language = domain::task_language_tx(db, &identity.task)?;
                                let question = &arguments["question"];
                                let display = json!({"question":question["text"],
                            "description":question["description"],"options":question["options"]});
                                if let Some(field) =
                                    crate::native_publication_language::mismatch_field(
                                        language,
                                        "user_question_request",
                                        &display,
                                    )
                                {
                                    return Ok(crate::native_publication_language::reply(
                                        language, &field,
                                    ));
                                }
                            }
                            channels::record_technical_recovery_tx(
                                db,
                                &identity,
                                &credential.channel_id,
                                &arguments,
                            )
                            .map(crate::native_sources::reply)
                        })
                        .map_err(tool_error)?,
                )
                .await;
                return crate::native_tool_errors::outcome(result);
            }
            if matches!(
                name,
                waits::dependency::REQUEST
                    | waits::dependency::CHECKPOINT
                    | waits::dependency::RESOLVE
            ) {
                let (credential, expected, operation) =
                    (self.credential.clone(), channel.clone(), name.to_owned());
                let result = receive(
                    self.executor
                        .write(move |db| {
                            let identity = channels::authenticate(
                                db,
                                &credential.channel_id,
                                credential.secret(),
                                true,
                            )?;
                            if !same(&identity, &expected) {
                                return Err(CoreError::Refused("channel_identity_changed"));
                            }
                            match operation.as_str() {
                                waits::dependency::REQUEST => waits::dependency::request(
                                    db,
                                    &identity,
                                    &credential.channel_id,
                                    &arguments,
                                ),
                                waits::dependency::CHECKPOINT => waits::dependency::checkpoint(
                                    db,
                                    &identity,
                                    &credential.channel_id,
                                    &arguments,
                                ),
                                _ => waits::dependency::resolve(
                                    db,
                                    &identity,
                                    &credential.channel_id,
                                    &arguments,
                                ),
                            }
                        })
                        .map_err(tool_error)?,
                )
                .await;
                if result.is_ok() {
                    self.dependency_changed.notify_waiters();
                }
                return crate::native_tool_errors::outcome(
                    result.map(crate::native_sources::reply),
                );
            }
            if name == "external_job_wait" {
                let path = arguments["path"].as_str().ok_or(Error::Invalid)?;
                if !crate::external_job_artifact::valid_path(path) {
                    return Err(Error::Refused("external_job_path_refused"));
                }
                let root = self.root.clone();
                let (c, expected) = (self.credential.clone(), channel.clone());
                let result = receive(
                    self.executor
                        .write(move |db| {
                            let i = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
                            if !same(&i, &expected)
                                || crate::native_project::identity_root(db, &i)? != root
                            {
                                return Err(CoreError::Refused("channel_identity_changed"));
                            }
                            let offered = cortex_engine::schema::catalogue(
                                &i.role,
                                i.profile.as_deref(),
                                i.stage.as_deref(),
                            )
                            .map_err(engine_error_to_core)?;
                            if !offered.iter().any(|tool| tool["name"] == "project_read") {
                                return Err(CoreError::Refused("tool_not_offered"));
                            }
                            let session = i
                                .session
                                .as_deref()
                                .ok_or(CoreError::Refused("stale_worker_authority"))?;
                            if arguments["watch"].as_bool() == Some(true) {
                                if arguments.get("timeout_seconds").is_some() {
                                    return Err(CoreError::Refused("invalid_external_job_wait"));
                                }
                                return waits::request_external_job_watch_tx(
                                    db,
                                    &i,
                                    &c.channel_id,
                                    session,
                                    arguments["path"]
                                        .as_str()
                                        .ok_or(CoreError::Refused("external_job_path_refused"))?,
                                    waits_ref(&arguments, "run_id")?,
                                    waits_ref(&arguments, "request_key")?,
                                    arguments["overall_timeout_seconds"]
                                        .as_u64()
                                        .unwrap_or(waits::EXTERNAL_JOB_WATCH_DEFAULT_SECONDS),
                                    arguments["stale_after_seconds"].as_u64().unwrap_or(
                                        waits::external_job_watch::DEFAULT_STALE_AFTER_SECONDS,
                                    ),
                                    &root.to_string_lossy(),
                                );
                            }
                            if arguments.get("stale_after_seconds").is_some() {
                                return Err(CoreError::Refused("invalid_external_job_wait"));
                            }
                            let window = arguments["timeout_seconds"].as_u64().unwrap_or(600);
                            waits::request_external_job_renewing_tx(
                                db,
                                &i,
                                &c.channel_id,
                                session,
                                arguments["path"]
                                    .as_str()
                                    .ok_or(CoreError::Refused("external_job_path_refused"))?,
                                waits_ref(&arguments, "run_id")?,
                                waits_ref(&arguments, "request_key")?,
                                window,
                                arguments["overall_timeout_seconds"].as_u64().unwrap_or(
                                    waits::EXTERNAL_JOB_DEFAULT_OVERALL_SECONDS.max(window),
                                ),
                            )
                        })
                        .map_err(tool_error)?,
                )
                .await;
                return crate::native_tool_errors::outcome(
                    result.map(crate::native_sources::reply),
                );
            }
            if name == "ask_question" && channel.role == "worker" {
                return match self.worker_question(channel, &arguments).await {
                    Err(Error::Refused(
                        code @ ("worker_question_mediation_unavailable"
                        | "worker_question_mediation_route_unavailable"
                        | "worker_question_mediation_launch_failed"
                        | "worker_question_mediation_turn_failed"
                        | "worker_question_mediation_invalid_translation"
                        | "worker_question_mediation_too_large"),
                    )) => Ok(crate::native_tool_errors::reply(code)),
                    result => result,
                };
            }
            let c = self.credential.clone();
            let expected = channel.clone();
            let name = name.to_owned();
            // A host command is admitted: the shared file's own writes are what is
            // proposal-only, so the command runs and `native_commands` reverts and
            // reports a write to a proposal-scope file after the run.
            if self.shared_file_proposal && name == "outside_write" {
                return Err(Error::Refused("shared_file_proposal_only"));
            }
            if self.worktree.is_some() && name == "outside_write" {
                return Err(Error::Refused("worktree_host_effect_unavailable"));
            }
            // Main keeps its existing policy. Linked checkouts require explicit
            // assignment coverage for brokered file writes.
            let scoped = self.worktree.is_some() || self.shared_file_proposal;
            if crate::native_project_ops::supports(&name) {
                let i = self.identity(true).await?;
                if !same(&i, &expected) {
                    return Err(Error::Refused("channel_identity_changed"));
                }
                return crate::native_tool_errors::outcome(
                    crate::native_project_ops::execute(
                        self.executor.clone(),
                        self.credential.clone(),
                        self.root.clone(),
                        self.permissions.clone(),
                        &name,
                        arguments,
                        scoped,
                    )
                    .await,
                );
            }
            if name == "check_preflight" {
                let i = self.identity(true).await?;
                if !same(&i, &expected) {
                    return Err(Error::Refused("channel_identity_changed"));
                }
                let probed = crate::native_context_tools::preflight(
                    self.root.clone(),
                    self.worktree.as_ref().map(|_| self.logical.clone()),
                    &arguments,
                )
                .await;
                // The tool's own parameter is `argv`, not the plan's `verification`.
                if let Err(error @ CoreError::VerificationEntries { .. }) = &probed {
                    if let Some(mut detail) =
                        crate::native_tool_errors::verification_detail(error, "argv")
                    {
                        detail["structuredContent"]["field"] = json!("argv");
                        return Ok(detail);
                    }
                }
                return crate::native_tool_errors::outcome(
                    probed.map(crate::native_sources::reply),
                );
            }
            if name == "peer_coordination"
                && crate::native_context_tools::peer_read_action(&arguments)
            {
                let reader_credential = c.clone();
                let channel = expected.clone();
                let result = receive(
                    self.executor
                        .read_store(move |store| {
                            let authenticate = |db: &rusqlite::Connection| {
                                channels::authenticate(
                                    db,
                                    &reader_credential.channel_id,
                                    reader_credential.secret(),
                                    true,
                                )
                            };
                            let (identity, value) = store.read(|db| {
                                let identity = authenticate(db)?;
                                if !same(&identity, &channel) {
                                    return Err(CoreError::Refused("channel_identity_changed"));
                                }
                                let value = crate::native_context_tools::read_peer_coordination(
                                    db, &identity, &arguments,
                                )?;
                                Ok((identity, value))
                            })?;
                            if store.read(authenticate)? != identity {
                                return Err(CoreError::Refused("channel_identity_changed"));
                            }
                            Ok((identity, value))
                        })
                        .map_err(tool_error)?,
                )
                .await;
                let result = match result {
                    Ok((identity, value)) => {
                        let bytes = serde_json::to_vec(&value)
                            .map_err(CoreError::from)
                            .map_err(tool_error)?;
                        if bytes.len() <= 32768 {
                            Ok(value)
                        } else {
                            receive(
                                self.executor
                                    .tool_read(c, move |store, credential, current| {
                                        if *current != identity {
                                            return Err(CoreError::Refused(
                                                "channel_identity_changed",
                                            ));
                                        }
                                        crate::native_commands::retain_tool_json(
                                            store, current, credential, &bytes, false,
                                        )
                                    })
                                    .map_err(tool_error)?,
                            )
                            .await
                        }
                    }
                    Err(error) => Err(error),
                };
                return crate::native_tool_errors::outcome(
                    result.map(crate::native_sources::reply),
                );
            }
            if crate::native_context_tools::supports(&name) {
                let state = self.workspace_state.clone();
                let recipient = self.root.clone();
                let result = receive(
                    self.executor
                        .publication(move |store| {
                            let i = store.read(|db| {
                                channels::authenticate(db, &c.channel_id, c.secret(), true)
                            })?;
                            if !same(&i, &expected) {
                                return Err(CoreError::Refused("channel_identity_changed"));
                            }
                            if name == "peer_coordination" {
                                return crate::native_context_tools::peer_coordination(
                                    store, &c, &i, &arguments,
                                );
                            }
                            if matches!(name.as_str(), "sprint_graph" | "sprint_task_result") {
                                return crate::native_context_tools::sprint_read(
                                    store,
                                    &c,
                                    &i,
                                    state.as_deref(),
                                    &recipient,
                                    &name,
                                    &arguments,
                                );
                            }
                            if name == "task_get_context" {
                                crate::native_context_tools::task_context(
                                    store,
                                    &i,
                                    &c.channel_id,
                                    arguments["include_plan"] == true,
                                    batched,
                                )
                            } else {
                                crate::native_context_tools::capsule(
                                    store, &c, &i, &arguments, batched,
                                )
                            }
                        })
                        .map_err(tool_error)?,
                )
                .await;
                return crate::native_tool_errors::outcome(
                    result.map(crate::native_sources::reply),
                );
            }
            if crate::native_commands::supports(&name) {
                let key = arguments["request_key"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                let result = crate::native_commands::execute(
                    self.executor.clone(),
                    self.credential.clone(),
                    self.root.clone(),
                    self.permissions.clone(),
                    self.protected_roots.clone(),
                    self.commands.clone(),
                    &name,
                    arguments,
                    false,
                    self.worktree.clone(),
                )
                .await;
                if let Err(error) = &result {
                    crate::native_commands::record_failure(
                        &self.executor,
                        &self.credential,
                        &key,
                        "command_call",
                        error,
                    )
                    .await;
                }
                return result.map_err(tool_error);
            }
            // An absolute host path is read outside the project's own path checks, so
            // the runtime decides it first by the same table every native read gets.
            if matches!(
                name.as_str(),
                "project_read" | "project_search" | "project_glob"
            ) && arguments["path"]
                .as_str()
                .is_some_and(|path| path.starts_with('/'))
            {
                if let Err(e) = crate::native_access::admit_host_read(
                    self.executor.clone(),
                    self.credential.clone(),
                    self.root.clone(),
                    self.permissions.clone(),
                    &name,
                    &arguments,
                    batched,
                )
                .await
                {
                    return Ok(crate::native_tool_errors::reply(e.code()));
                }
            }
            if name == "project_read" && !batched {
                if let Some(observed) = self.observe_project_read(channel, &arguments).await? {
                    return self
                        .commit_project_read(channel, arguments, false, observed)
                        .await;
                }
            }
            if crate::native_project::supports(&name) || crate::native_sources::supports(&name) {
                let root = self.root.clone();
                // A protected project path (Cortex private state, Git controls) is
                // decided by the runtime first; the admission covers only this call.
                // A batched read never waits for an owner: there a protected path keeps
                // its refusal, and a direct project_read asks.
                let protection = (!batched
                    && matches!(
                        name.as_str(),
                        "project_read" | "project_write" | "project_edit"
                    ))
                .then(|| arguments["path"].as_str())
                .flatten()
                .and_then(|path| {
                    crate::native_project::protected(&root, path).map(|p| (path.to_owned(), p))
                });
                if let Some((_, protection)) = &protection {
                    if let Err(e) = crate::native_access::admit_protected(
                        self.executor.clone(),
                        self.credential.clone(),
                        root.clone(),
                        self.permissions.clone(),
                        &name,
                        &arguments,
                        *protection,
                    )
                    .await
                    {
                        return Ok(crate::native_tool_errors::reply(e.code()));
                    }
                }
                let admitted = protection.map(|(path, _)| path);
                let read_output = name == "read_large_output";
                let assignment_files = self.assignment_files.clone();
                let file_page = name == "read_source" && crate::native_sources::assignment_reference(&arguments);
                let audit_output = !batched && read_output;
                let command_status = if name == "command_status" {
                    let reference = waits_ref(&arguments, "tool_call_ref").map_err(tool_error)?;
                    Some((
                        reference.to_owned(),
                        self.command_monitor_active(reference).await,
                    ))
                } else {
                    None
                };
                // Captured here: the closure runs on a store thread, outside the
                // request's task-local lifetime.
                let wire = cortex_engine::broker::command_cancellation();
                use crate::native_project::ProjectStep;
                let execute = move |store: &cortex_core::Store, c: &Credential, i: &Identity| {
                    if !same(i, &expected) {
                        return Err(CoreError::Refused("channel_identity_changed"));
                    }
                    if let Some((reference, monitor_active)) = command_status {
                        crate::native_command_handles::import_unobserved(
                            store,
                            &i.task,
                            &c.channel_id,
                            &reference,
                            monitor_active,
                        )?;
                    }
                    if crate::native_project::supports(&name) {
                        let _admitted = admitted
                            .as_deref()
                            .map(crate::native_project::Admitted::enter);
                        crate::native_project::begin_bound(
                            store,
                            i,
                            c,
                            &name,
                            &arguments,
                            batched,
                            &root,
                            scoped,
                            wire.as_ref(),
                        )
                    } else {
                        crate::native_sources::execute(
                            store,
                            i,
                            &c.channel_id,
                            &name,
                            &arguments,
                            batched,
                            &root,
                            &assignment_files,
                        )
                        .map(ProjectStep::Reply)
                    }
                };
                // Reading retained output needs this task's committed receipts.
                // Status imports and each mutation boundary retain their full barrier.
                let pending = if read_output || file_page {
                    self.executor.tool_read(c, execute)
                } else {
                    self.executor.publication(move |store| {
                        let i = store.read(|db| {
                            channels::authenticate(db, &c.channel_id, c.secret(), true)
                        })?;
                        execute(store, &c, &i)
                    })
                };
                let result = match receive(pending.map_err(tool_error)?).await {
                    Ok(ProjectStep::Reply(value)) => Ok(value),
                    Ok(ProjectStep::Write(plan)) => {
                        match tokio::task::spawn_blocking(move || plan.stage()).await {
                            Ok(Ok(staged)) => {
                                let pending = self
                                    .executor
                                    .publication(move |store| staged.publish(store));
                                receive(pending.map_err(tool_error)?).await
                            }
                            Ok(Err(error)) => Err(error),
                            Err(_) => Err(CoreError::Refused("file_outcome_unknown")),
                        }
                    }
                    Err(error) => Err(error),
                };
                if audit_output {
                    if let Ok(result) = &result {
                        if let Some(page) =
                            crate::native_skill_receipts::output_page(&result["structuredContent"])
                        {
                            self.record_skill_delivery(channel, vec![page]).await?;
                        }
                    }
                }
                // Project and source failures were already tool errors; they now
                // carry the structured code, field and corrective hint.
                return Ok(match result {
                    Ok(v) => crate::native_tool_errors::enrich(v),
                    Err(e) => crate::native_tool_errors::reply(e.code()),
                });
            }
            if name == crate::native_release_verification::TOOL {
                let result = crate::native_release_verification::execute(
                    self.executor.clone(),
                    self.credential.clone(),
                    arguments,
                )
                .await;
                return crate::native_tool_errors::outcome(
                    result.map(crate::native_sources::reply),
                );
            }
            if name == crate::native_route_request::TOOL {
                let result = crate::native_route_request::execute(
                    self.executor.clone(),
                    self.credential.clone(),
                    self.routes.clone(),
                    self.logical.clone(),
                    arguments,
                )
                .await;
                return crate::native_tool_errors::outcome(
                    result.map(crate::native_sources::reply),
                );
            }
            if crate::native_sprint_revision::supports(&name) {
                return crate::native_sprint_revision::execute(
                    self.executor.clone(),
                    self.credential.clone(),
                    self.workspace_state.clone(),
                    arguments,
                )
                .await
                .map_err(tool_error);
            }
            if crate::native_sprint_plan::supports(&name) {
                return crate::native_sprint_plan::execute(
                    self.executor.clone(),
                    self.credential.clone(),
                    arguments,
                    self.root.clone(),
                    self.worktree_receipt(),
                )
                .await
                .map_err(tool_error);
            }
            if crate::native_access::supports(&name) {
                return crate::native_access::execute(
                    self.executor.clone(),
                    self.credential.clone(),
                    self.root.clone(),
                    self.permissions.clone(),
                    self.protected_roots.clone(),
                    self.commands.clone(),
                    &name,
                    arguments,
                    false,
                )
                .await
                .map_err(tool_error);
            }
            if crate::native_task_proposals::supports(&name) {
                let identity = self.identity(true).await?;
                if !same(&identity, &expected) {
                    return Err(tool_error(CoreError::Refused("channel_identity_changed")));
                }
                let result = crate::native_task_proposals::execute(
                    &self.executor,
                    self.workspace_state.clone(),
                    self.credential.clone(),
                    identity,
                    &name,
                    arguments,
                )
                .await;
                return crate::native_tool_errors::outcome(
                    result.map(crate::native_sources::reply),
                );
            }
            if name == crate::native_related::TOOL {
                let state = self.workspace_state.clone();
                let result = receive(
                    self.executor
                        .read_store(move |store| {
                            let i = store.read(|db| {
                                channels::authenticate(db, &c.channel_id, c.secret(), true)
                            })?;
                            if !same(&i, &expected) {
                                return Err(CoreError::Refused("channel_identity_changed"));
                            }
                            crate::native_documents::validate(
                                &i,
                                crate::native_related::TOOL,
                                &arguments,
                            )?;
                            let value = crate::native_related::read(
                                store,
                                state.as_deref(),
                                &i,
                                &arguments,
                            )?;
                            crate::native_documents::authenticate(store, &c, &i)?;
                            Ok(value)
                        })
                        .map_err(tool_error)?,
                )
                .await;
                return crate::native_tool_errors::outcome(
                    result.map(crate::native_sources::reply),
                );
            }
            if name == "audit_predecessor_check" {
                let i = self.identity(true).await?;
                if !same(&i, &expected) {
                    return Err(Error::Refused("channel_identity_changed"));
                }
                return crate::native_tool_errors::outcome(
                    crate::native_check_audit::execute(&self.executor, c, i, arguments).await,
                );
            }
            if crate::native_documents::read_only(&name) {
                // A read tool runs on the reader pool, never queued behind the writer
                // lane or its fsync. Required receipts commit before delivery.
                // Optional receipts queue ahead of later progress and result checks.
                let state = self.workspace_state.clone();
                let (rc, rexpected, rname, rarguments) =
                    (c.clone(), expected.clone(), name.clone(), arguments.clone());
                let read = receive(
                    self.executor
                        .read_store(move |store| {
                            let i = store.read(|db| {
                                channels::authenticate(db, &rc.channel_id, rc.secret(), true)
                            })?;
                            if !same(&i, &rexpected) {
                                return Err(CoreError::Refused("channel_identity_changed"));
                            }
                            let (value, receipt) = crate::native_documents::workspace_read_tool(
                                store,
                                state.as_deref(),
                                &rc,
                                &i,
                                &rname,
                                &rarguments,
                            )?;
                            Ok((i, value, receipt))
                        })
                        .map_err(tool_error)?,
                )
                .await;
                match read {
                    Err(e) if e.code() == "storage_read_lane" => {}
                    Err(e) => return Err(tool_error(e)),
                    Ok((i, value, receipt)) => {
                        if let Some(receipt) = receipt {
                            let required = receipt.required();
                            if required && batched {
                                return Err(tool_error(CoreError::Refused(
                                    "required_report_direct_read",
                                )));
                            }
                            let committed = self
                                .executor
                                .write_channel_receipt(c.clone(), move |db, credential, current| {
                                    receipt.record(db, credential, current)
                                })
                                .map_err(tool_error)?;
                            if required {
                                receive(committed).await.map_err(tool_error)?;
                            }
                        }
                        // Only an oversized direct reply needs the writer here. A batch
                        // measures the original structured result at its own boundary.
                        let oversized = (!batched)
                            .then(|| serde_json::to_vec(&value))
                            .transpose()
                            .map_err(CoreError::from)
                            .map_err(tool_error)?
                            .filter(|bytes| bytes.len() > 32768);
                        let value = if let Some(bytes) = oversized {
                            receive(
                                self.executor
                                    .tool_read(c, move |store, credential, current| {
                                        if current != &i {
                                            return Err(CoreError::Refused(
                                                "channel_identity_changed",
                                            ));
                                        }
                                        crate::native_commands::retain_tool_json(
                                            store, current, credential, &bytes, false,
                                        )
                                    })
                                    .map_err(tool_error)?,
                            )
                            .await
                            .map_err(tool_error)?
                        } else {
                            value
                        };
                        return Ok(json!({"content":[{"type":"text","text":value.to_string()}],
                            "structuredContent":value,"isError":false}));
                    }
                }
            }
            if crate::native_documents::supports(&name) {
                let state = self.workspace_state.clone();
                let value = receive(
                    self.executor
                        .publication(move |store| {
                            let i = store.read(|db| {
                                channels::authenticate(db, &c.channel_id, c.secret(), true)
                            })?;
                            if !same(&i, &expected) {
                                return Err(CoreError::Refused("channel_identity_changed"));
                            }
                            if crate::native_documents::read_only(&name) {
                                crate::native_documents::execute_workspace_read(
                                    store,
                                    state.as_deref(),
                                    &c,
                                    &i,
                                    &name,
                                    &arguments,
                                    batched,
                                )
                            } else {
                                match crate::native_documents::execute(
                                    store, &c, &i, &name, &arguments,
                                ) {
                                    Err(CoreError::Refused(
                                        code @ ("deliverable_output_missing"
                                        | "deliverable_output_wrong_node"
                                        | "deliverable_output_duplicate"),
                                    )) => Ok(crate::native_results::refusal_reply_with(code, None)),
                                    Err(CoreError::Refused("publication_language_mismatch")) => {
                                        use crate::native_publication_language::{
                                            reply, REPORT_LANGUAGE,
                                        };
                                        Ok(reply(REPORT_LANGUAGE, "report"))
                                    }
                                    result => result,
                                }
                            }
                        })
                        .map_err(tool_error)?,
                )
                .await
                .map_err(tool_error)?;
                if value["isError"] == true {
                    return Ok(value);
                }
                return Ok(json!({"content":[{"type":"text","text":value.to_string()}],
                    "structuredContent":value,"isError":false}));
            }
            if name == "list_route_options" {
                if channel.role != "coordinator" {
                    return Err(Error::Refused("tool_refused"));
                }
                let routes = self
                    .routes
                    .clone()
                    .ok_or(Error::Refused("route_options_unavailable"))?;
                let root = self.logical.clone();
                let mcp = self.mcp.clone();
                let value = receive(
                    self.executor
                        .read(move |db| {
                            let i = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
                            if !same(&i, &expected) {
                                return Err(CoreError::Refused("channel_identity_changed"));
                            }
                            if arguments != json!({}) {
                                return Err(CoreError::Refused("invalid_arguments"));
                            }
                            let evidence = cortex_core::routing::evidence(db, &i.task, &root)?;
                            let mut menu = routes.menu(&root, &evidence)?;
                            menu["worker_mcp_grants"] = match mcp.reloaded() {
                                Ok(registry) => registry.as_ref().unwrap_or(&mcp).planning_grants(&expected),
                                Err(error) => json!({"unavailable":error.code()}),
                            };
                            let mut query = db.prepare(
                                "SELECT c.assignment_id,c.attempt_id,json_extract(e.payload_json,'$.server'),
                                        json_extract(e.payload_json,'$.reason')
                                 FROM runtime_events e JOIN trusted_channels c
                                   ON c.channel_id=json_extract(e.payload_json,'$.channel_id') AND c.task_id=e.task_id
                                 WHERE e.task_id=? AND e.type='NATIVE_EXTERNAL_MCP_WITHHELD' AND c.role='worker'
                                 ORDER BY e.id DESC LIMIT 16",
                            )?;
                            let withheld = query.query_map([&i.task], |row| {
                                Ok(json!({"assignment":row.get::<_,Option<String>>(0)?,
                                    "attempt":row.get::<_,Option<String>>(1)?,
                                    "server":row.get::<_,String>(2)?, "reason":row.get::<_,String>(3)?}))
                            })?.collect::<Result<Vec<_>, _>>()?;
                            menu["recent_worker_mcp_withheld"] = json!(withheld);
                            Ok(menu)
                        })
                        .map_err(tool_error)?,
                )
                .await
                .map_err(tool_error)?;
                return Ok(
                    json!({"content":[{"type":"text","text":value.to_string()}],"structuredContent":value,"isError":false}),
                );
            }
            if name == "list_project_skills" {
                if !same(&self.identity(true).await?, channel) {
                    return Err(Error::Refused("channel_identity_changed"));
                }
                let Some(catalogue) = self.project_skills.get() else {
                    return Ok(crate::native_tool_errors::reply(
                        "project_skills_unavailable",
                    ));
                };
                return Ok(match catalogue.page(&arguments) {
                    Ok(page) => crate::native_sources::reply(page),
                    Err(code) => crate::native_tool_errors::reply(code),
                });
            }
            if name == "read_skill" {
                let value = receive(
                    self.executor
                        .read(move |db| {
                            let i = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
                            if !same(&i, &expected) {
                                return Err(CoreError::Refused("channel_identity_changed"));
                            }
                            let tools = cortex_engine::schema::catalogue(
                                &i.role,
                                i.profile.as_deref(),
                                i.stage.as_deref(),
                            )
                            .map_err(engine_error_to_core)?;
                            let tool = tools
                                .iter()
                                .find(|t| t["name"] == "read_skill")
                                .ok_or(CoreError::Refused("tool_refused"))?;
                            let valid =
                                cortex_engine::schema::validate(&tool["inputSchema"], &arguments)
                                    .is_ok()
                                    && arguments["skill"].is_string();
                            let profile = i.profile.unwrap_or_else(|| "orchestrator".into());
                            let project = crate::native_skills::project_files(
                                &i.role,
                                Some(profile.as_str()).filter(|_| i.role == "worker"),
                                i.stage.as_deref(),
                            );
                            Ok((valid, profile, project, arguments))
                        })
                        .map_err(tool_error)?,
                )
                .await
                .map_err(tool_error)?;
                // Channel authority is settled above; a skill that cannot be read is a
                // precise, correctable tool error, never a bare authority refusal.
                let (valid, profile, project, arguments) = value;
                let root = self.root.clone();
                let catalogue = self.project_skills.get().cloned();
                let result = tokio::task::spawn_blocking(move || {
                    let skill = arguments["skill"].as_str().unwrap_or("");
                    if valid {
                        crate::native_skills::read_published(
                            &root,
                            &profile,
                            skill,
                            catalogue.as_deref().filter(|_| project),
                        )
                    } else {
                        crate::native_skills::invalid(skill, &profile, project)
                    }
                })
                .await
                .map_err(|_| Error::Unknown)?;
                if !batched && result["isError"] == false {
                    if let Some(skill) =
                        crate::native_skill_receipts::body_metadata(&result["structuredContent"])
                    {
                        self.record_skill_delivery(
                            channel,
                            vec![crate::native_skill_receipts::Delivery::Inline(skill)],
                        )
                        .await?;
                    }
                }
                return Ok(result);
            }
            if name == "verification_submit" {
                let i = self.identity(true).await?;
                let task = i.task;
                let actor = c.channel_id.clone();
                let key = arguments["request_key"]
                    .as_str()
                    .ok_or(Error::Invalid)?
                    .to_owned();
                let replay=receive(self.executor.read(move|db|Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM runtime_requests WHERE task_id=? AND actor=? AND request_key=?)",(&task,&actor,&key),|r|r.get::<_,bool>(0))?)).map_err(tool_error)?).await.map_err(tool_error)?;
                if !replay {
                    if let Err(error) = crate::native_effects::checkout_preflight(
                        self.root.clone(),
                        self.worktree.as_ref().map(|_| self.logical.clone()),
                        &arguments["verification"],
                    )
                    .await
                    {
                        return Ok(content_refusal("verification", error, None));
                    }
                }
            }
            let mut reopened_inputs = None;
            if matches!(name.as_str(), "start_review" | "start_verification") {
                let shown = self.shown_phase.snapshot();
                let phase = if name == "start_review" {
                    "review"
                } else {
                    "verification"
                };
                if !self.ordinary_coordinator || channel.role != "coordinator" {
                    return Err(Error::Forbidden);
                }
                return crate::native_tool_errors::outcome(
                    receive(
                        self.executor
                            .write(move |db| {
                                let i =
                                    channels::authenticate(db, &c.channel_id, c.secret(), true)?;
                                if !same(&i, &expected)
                                    || i.role != "coordinator"
                                    || i.assignment.is_some()
                                    || i.stage.is_some()
                                {
                                    return Err(CoreError::Refused("channel_identity_changed"));
                                }
                                crate::native_documents::validate(&i, &name, &arguments)?;
                                let key = arguments["request_key"]
                                    .as_str()
                                    .ok_or(CoreError::Refused("invalid_request_key"))?;
                                let value = lifecycle::completion::start_phase_tx(
                                    db,
                                    &i.task,
                                    &c.channel_id,
                                    key,
                                    &name,
                                    &arguments,
                                    shown.readiness_event(&i, phase),
                                )?;
                                Ok(json!({"content":[{"type":"text","text":value.to_string()}],
                                    "structuredContent":value,"isError":false}))
                            })
                            .map_err(tool_error)?,
                    )
                    .await,
                );
            }
            if name == "plan_submit" {
                if !self.ordinary_coordinator && arguments.get("next_phase").is_some() {
                    return Err(Error::Forbidden);
                }
                let i = self.identity(true).await?;
                if !same(&i, &expected) {
                    return Err(Error::Refused("channel_identity_changed"));
                }
                let task = i.task.clone();
                let actor = c.channel_id.clone();
                let key = arguments["request_key"]
                    .as_str()
                    .ok_or(Error::Invalid)?
                    .to_owned();
                let mut submission = arguments.clone();
                let credential = c.clone();
                let ordinary = self.ordinary_coordinator;
                let (advance, checked)=receive(self.executor.read(move|db|{
                    let replay=db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM runtime_requests WHERE task_id=? AND actor=? AND request_key=?)",
                    (&task,&actor,&key),|r|r.get::<_,bool>(0))?;
                    if replay {
                        return Ok((None, None));
                    }
                    if ordinary {
                        let current = channels::authenticate(db, &actor, credential.secret(), true)?;
                        if current != i {
                            return Err(CoreError::Refused("channel_identity_changed"));
                        }
                        if let Some(advance) = lifecycle::completion::unchanged_submission_advance(
                            db, &task, &actor, &key, &submission,
                        )? {
                            crate::native_documents::validate(&current, "plan_submit", &submission)?;
                            return Ok((Some(advance), None));
                        }
                    }
                    let submitted = submission["plan"].take();
                    Ok((None, Some(match lifecycle::plan::reopened_execution(db, &task)? {
                        Some(event) => Err((event, task, submitted)),
                        None => Ok(lifecycle::plan::validate_submission(db, &task, &submitted)),
                    })))
                }).map_err(tool_error)?).await.map_err(tool_error)?;
                if let Some(advance) = advance {
                    let value = json!({
                        "code":"plan_phase_decision_required","recorded":false,
                        "recommended_call":{"name":format!("start_{}",advance["advance"].as_str().ok_or(Error::Invalid)?),"arguments":{"request_key":advance["request_key"]}},
                        "message":"This proposal matches the accepted plan. To advance it, send the recommended call. To change the plan, submit it with only the affected steps revised.",
                    });
                    return Ok(json!({"content":[{"type":"text","text":value.to_string()}],
                        "structuredContent":value,"isError":true}));
                }
                if let Some(checked) = checked {
                    let checked = match checked {
                        Ok(checked) => checked,
                        Err((event, task, submitted)) => {
                            let (_, files) =
                                crate::native_effects::observe_manifest(self.root.clone())
                                    .await
                                    .map_err(tool_error)?;
                            let inputs = lifecycle::plan::ReopenedManifest { event, files };
                            let (checked, inputs) = receive(
                                self.executor
                                    .read(move |db| {
                                        let checked = lifecycle::plan::validate_observed_submission(
                                            db,
                                            &task,
                                            &submitted,
                                            Some(&inputs),
                                        );
                                        Ok((checked, inputs))
                                    })
                                    .map_err(tool_error)?,
                            )
                            .await
                            .map_err(tool_error)?;
                            reopened_inputs = Some(inputs);
                            checked
                        }
                    };
                    let canonical = match checked {
                        Ok(plan) => plan,
                        Err(error) => {
                            return Ok(content_refusal("plan", error, Some(&arguments["plan"])))
                        }
                    };
                    if let Err(error) = crate::native_effects::plan_preflight(
                        self.root.clone(),
                        self.worktree.as_ref().map(|_| self.logical.clone()),
                        &canonical,
                    )
                    .await
                    {
                        return Ok(content_refusal("plan", error, Some(&arguments["plan"])));
                    }
                }
            }
            if name == "result_submit" {
                let mut evidence = if channel.stage.as_deref() == Some("review")
                    || arguments["checks"]
                        .as_array()
                        .is_some_and(|checks| checks.iter().any(|c| c["outcome"] == "passed"))
                {
                    // A failed checkout-wide observation cannot certify an exact
                    // project revision. A check may still prove its independently
                    // retained work-set binding, and a scoped review binds its files.
                    crate::native_effects::observe(self.root.clone())
                        .await
                        .unwrap_or_else(|_| EvidenceSnapshot {
                            incomplete: true,
                            ..Default::default()
                        })
                } else {
                    EvidenceSnapshot::default()
                };
                if let Some(checkout) = self.worktree_receipt() {
                    evidence.checkout_evidence = Some(json!({"checkout":checkout,"cwd":self.root}));
                }
                let delivery_root = self.root.clone();
                let delivery_scoped = self.worktree.is_some();
                let cited: Vec<String> = arguments["checks"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|check| check["tool_call_ref"].as_str().map(str::to_owned))
                    .collect();
                let submitting_reviewer = expected.stage.as_deref() == Some("review");
                let cleanup_channel = c.channel_id.clone();
                let commands = self.commands.clone();
                let superseded_commands = commands
                    .lock()
                    .await
                    .iter()
                    .filter(|(reference, command)| {
                        command.channel == cleanup_channel && !cited.contains(reference)
                    })
                    .map(|(reference, _)| reference.clone())
                    .collect::<Vec<_>>();
                // A check-only call answers with what the real submission would refuse
                // and changes nothing: no record, no cleanup of uncited commands.
                if arguments["check_only"] == true {
                    let checked = self
                        .executor
                        .publication(move |store| {
                            let i = store.read(|db| {
                                channels::authenticate(db, &c.channel_id, c.secret(), true)
                            })?;
                            if !same(&i, &expected) {
                                return Err(CoreError::Refused("channel_identity_changed"));
                            }
                            let tools = cortex_engine::schema::catalogue(
                                &i.role,
                                i.profile.as_deref(),
                                i.stage.as_deref(),
                            )
                            .map_err(engine_error_to_core)?;
                            let tool = tools
                                .iter()
                                .find(|t| t["name"] == name)
                                .ok_or(CoreError::Refused("tool_refused"))?;
                            cortex_engine::schema::validate(&tool["inputSchema"], &arguments)
                                .map_err(|_| CoreError::Refused("invalid_arguments"))?;
                            crate::native_results::check_only(
                                store,
                                &c,
                                &i,
                                &arguments,
                                evidence,
                                &superseded_commands,
                                submitting_reviewer,
                            )
                        })
                        .map_err(tool_error)?;
                    let value = receive(checked).await.map_err(tool_error)?;
                    return Ok(json!({"content":[{"type":"text","text":value.to_string()}],
                        "structuredContent":value,"isError":false}));
                }
                let review = if submitting_reviewer {
                    let credential = c.clone();
                    let reviewer = expected.clone();
                    let input = receive(
                        self.executor
                            .read(move |db| {
                                let i = channels::authenticate(
                                    db,
                                    &credential.channel_id,
                                    credential.secret(),
                                    true,
                                )?;
                                if !same(&i, &reviewer) {
                                    return Err(CoreError::Refused("channel_identity_changed"));
                                }
                                let assignment = i
                                    .assignment
                                    .as_deref()
                                    .ok_or(CoreError::Refused("worker_required"))?;
                                crate::native_results::ReviewInput::read(db, &i.task, assignment)
                            })
                            .map_err(tool_error)?,
                    )
                    .await;
                    let root = self.root.clone();
                    let digest = evidence.project_digest.clone();
                    Some(
                        tokio::task::spawn_blocking(move || input?.prepare(root, digest))
                            .await
                            .map_err(|_| Error::Unknown)?,
                    )
                } else {
                    None
                };
                let outcome = self
                    .executor
                    .publication(move |store| {
                        let i = store.read(|db| {
                            channels::authenticate(db, &c.channel_id, c.secret(), true)
                        })?;
                        if !same(&i, &expected) {
                            return Err(CoreError::Refused("channel_identity_changed"));
                        }
                        let submitted = (|| {
                            let tools = cortex_engine::schema::catalogue(
                                &i.role,
                                i.profile.as_deref(),
                                i.stage.as_deref(),
                            )
                            .map_err(engine_error_to_core)?;
                            let tool = tools
                                .iter()
                                .find(|t| t["name"] == name)
                                .ok_or(CoreError::Refused("tool_refused"))?;
                            cortex_engine::schema::validate(&tool["inputSchema"], &arguments)
                                .map_err(|_| CoreError::Refused("invalid_arguments"))?;
                            crate::native_results::submit_prepared(
                                store,
                                &c,
                                &i,
                                &arguments,
                                evidence,
                                &superseded_commands,
                                review.as_ref(),
                            )
                        })();
                        // A refusal names exactly what is missing: report sections, or
                        // the items the worker still has to do in this same session.
                        let missing = match &submitted {
                            Err(error) => crate::native_results::refusal_missing(
                                store,
                                &c,
                                &i,
                                &arguments,
                                error.code(),
                            ),
                            _ => None,
                        };
                        // Every refusal of an authenticated worker's result is retained
                        // by its code and named items, so the owner can see why no
                        // result exists and a continuation can repeat what is open.
                        if let Err(error) = &submitted {
                            let _ = crate::native_results::record_refusal(
                                store,
                                &c,
                                &i,
                                error.code(),
                                missing.as_deref(),
                                &superseded_commands,
                            );
                        }
                        // A review coverage refusal carries the current pages of what is
                        // missing, read for the reviewer on its channel (counts as read).
                        let inline = match (&submitted, missing.as_deref()) {
                            (Err(error), Some(items)) => crate::native_review_delivery::inline(
                                store,
                                &c,
                                &i,
                                &delivery_root,
                                delivery_scoped,
                                error.code(),
                                items,
                            ),
                            _ => None,
                        };
                        Ok((submitted, missing, inline))
                    })
                    .map_err(tool_error)?;
                // Once the result commits it revokes this exact attempt channel.
                // Keep cleanup owned even if the submitting call disconnects.
                let dependency_changed = self.dependency_changed.clone();
                let (outcome, missing, inline) = tokio::spawn(async move {
                    let outcome = receive(outcome).await?;
                    if outcome.0.is_ok() {
                        dependency_changed.notify_waiters();
                        stop_uncited(&commands, &cleanup_channel, &cited).await;
                    }
                    Ok::<_, CoreError>(outcome)
                })
                .await
                .map_err(|_| Error::Unknown)?
                .map_err(tool_error)?;
                return match outcome {
                    Ok(value) => Ok(json!({"content":[{"type":"text","text":value.to_string()}],
                        "structuredContent":value,"isError":false})),
                    // A correctable content refusal goes back to the worker with its code
                    // and correction, so it can submit again in the same turn.
                    Err(error) if crate::native_results::correctable(error.code()) => {
                        let reply = crate::native_results::submission_refusal(
                            error.code(),
                            missing,
                            submitting_reviewer,
                        );
                        Ok(match inline {
                            Some(delivery) => {
                                crate::native_review_delivery::attach(reply, delivery)
                            }
                            None => reply,
                        })
                    }
                    Err(error) => Err(tool_error(error)),
                };
            }
            let routing = self.routes.clone();
            let root = self.logical.clone();
            let synthesis = matches!(name.as_str(), "synthesis_submit" | "answer_submit");
            // A plan that drops or rewords an outcome of the plan in force is answered with
            // the exact outcomes to carry, so the coordinator corrects it in the same turn.
            let outcome_plan = (matches!(name.as_str(), "plan_submit" | "steer_plan")
                && channel.role == "coordinator")
                .then(|| arguments.get("plan").cloned())
                .flatten();
            let steering_source = (name == "steer_plan")
                .then(|| arguments["source_request"].as_str().map(str::to_owned))
                .flatten();
            let targeted_steering = name == "steer_plan" && arguments.get("changes").is_some();
            let outcome_key = arguments["request_key"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let outcome_relief = name == "plan_submit";
            let execution_root = self.root.clone();
            // Scope the evidence to this submitted plan, not to everything the
            // task's earlier coordinator sessions happened to read.
            let plan_inputs = if name == "plan_submit" && channel.role == "coordinator" {
                crate::native_project::prepare_plan_inputs(
                    &self.executor,
                    c.clone(),
                    execution_root.clone(),
                    self.worktree_receipt(),
                    outcome_key.clone(),
                    &arguments["plan"],
                )
                .await
                .map_err(tool_error)?
            } else {
                None
            };
            let mut answer_evidence = if name == "answer_submit" && channel.role == "coordinator" {
                let i = self.identity(true).await?;
                if !same(&i, &expected) {
                    return Err(Error::Refused("channel_identity_changed"));
                }
                let actor = c.channel_id.clone();
                let key = arguments["request_key"]
                    .as_str()
                    .ok_or(Error::Invalid)?
                    .to_owned();
                let planned_answer = receive(
                    self.executor.read(move |db| {
                        Ok(db.query_row(
                            "SELECT revision>0 AND state='PLANNING' AND NOT EXISTS(
                                SELECT 1 FROM runtime_requests WHERE task_id=t.task_id AND actor=? AND request_key=?
                            ) FROM runtime_tasks t WHERE task_id=?",
                            (&actor, &key, &i.task),
                            |row| row.get::<_, bool>(0),
                        )?)
                    }).map_err(tool_error)?,
                ).await.map_err(tool_error)?;
                if planned_answer {
                    let mut evidence = crate::native_effects::observe(execution_root.clone())
                        .await
                        .map_err(tool_error)?;
                    if let Some(checkout) = self.worktree_receipt() {
                        evidence.checkout_evidence =
                            Some(json!({"checkout":checkout,"cwd":execution_root}));
                    }
                    Some(evidence)
                } else {
                    None
                }
            } else {
                None
            };
            let value = receive(
                self.executor
                    .write(move |db| {
                        let i = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
                        if !same(&i, &expected) {
                            return Err(CoreError::Refused("channel_identity_changed"));
                        }
                        let tools = cortex_engine::schema::catalogue(
                            &i.role,
                            i.profile.as_deref(),
                            i.stage.as_deref(),
                        )
                        .map_err(engine_error_to_core)?;
                        let tool = tools
                            .iter()
                            .find(|t| t["name"] == name)
                            .ok_or(CoreError::Refused("tool_refused"))?;
                        // Older escalation schemas permitted an omitted question.
                        // An authenticated channel may replay its own exact
                        // receipt, without dispatching another mutation.
                        if name == "escalation_request" && arguments.get("question").is_none() {
                            if let Some(key) = arguments["request_key"].as_str() {
                                let recorded: bool = db.query_row(
                                    "SELECT EXISTS(SELECT 1 FROM runtime_requests
                                     WHERE task_id=? AND actor=? AND request_key=?
                                     AND operation='escalation_request')",
                                    (&i.task, &c.channel_id, key), |row| row.get(0),
                                )?;
                                if recorded {
                                    return lifecycle::request_tx(db, &i.task, &c.channel_id, key,
                                        &name, &arguments, || Err(CoreError::Refused("invalid_escalation_replay")));
                                }
                            }
                        }
                        cortex_engine::schema::validate(&tool["inputSchema"], &arguments)
                            .map_err(engine_error_to_core)?;
                        if name == "user_question_request"
                            && i.stage.as_deref() == Some(lifecycle::obstacles::DECISION_STAGE)
                        {
                            let key = arguments["request_key"].as_str().ok_or(CoreError::Refused("invalid_request_key"))?;
                            let recorded: bool = db.query_row(
                                "SELECT EXISTS(SELECT 1 FROM runtime_requests WHERE task_id=? AND actor=? AND request_key=?)",
                                (&i.task, &c.channel_id, key), |row| row.get(0),
                            )?;
                            if recorded {
                                return lifecycle::request_tx(db, &i.task, &c.channel_id, key, &name, &arguments,
                                    || Err(CoreError::Refused("question_receipt_missing")));
                            }
                        }
                        let mut display_in_task_language = true;
                        if let Some((language, field)) = crate::native_publication_language::live_mismatch(
                            db, &i, &c.channel_id, &name, &arguments,
                        )? {
                            if name == "user_question_request"
                                && i.stage.as_deref() == Some(lifecycle::obstacles::DECISION_STAGE)
                                && lifecycle::obstacles::has_retained_worker_question(db, &i.task, &c.channel_id)?
                            {
                                display_in_task_language = false;
                            } else {
                                return Ok(crate::native_publication_language::reply(language, &field));
                            }
                        }
                        if name == "synthesis_submit" && i.role == "coordinator" {
                            return synthesis_reply(db, &i.task, &arguments);
                        }
                        let key = arguments["request_key"]
                            .as_str()
                            .ok_or(CoreError::Refused("invalid_request_key"))?;
                        // A plan whose visual inspection can never fit the input budget is
                        // refused here, before any assignment exists. A replay of a recorded
                        // request is answered from its receipt, never re-measured.
                        if matches!(name.as_str(), "plan_submit" | "steer_plan" | "handoff_retry") && i.role == "coordinator" {
                            let recorded: bool = db.query_row(
                                "SELECT EXISTS(SELECT 1 FROM runtime_requests WHERE task_id=? AND actor=? AND request_key=?)",
                                (&i.task, &c.channel_id, key), |r| r.get(0),
                            )?;
                            if !recorded {
                                if let Some(reply) = assignment_requirements::preflight(db, &i.task, &name, &arguments)? {
                                    return Ok(reply);
                                }
                                if let Some(reply) = crate::native_visual_evidence::plan_preflight_reply(
                                    &execution_root, &name, &arguments,
                                ) {
                                    return Ok(reply);
                                }
                            }
                        }
                        match name.as_str() {
                            "steer_plan" | "steer_worker" => lifecycle::steering::active_action_tx(db, &i, &c.channel_id, &name, &arguments),
                            "plan_submit" if i.role == "coordinator" => {
                                let replay:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM runtime_requests WHERE task_id=? AND actor=? AND request_key=?)",
                                    (&i.task,&c.channel_id,key),|r|r.get(0))?;
                                let hints=if !replay {
                                    if let Some(refusal) = crate::native_project::commit_plan_inputs(
                                        db, &execution_root, &i, &c.channel_id, plan_inputs,
                                    )? {
                                        return Ok(refusal);
                                    }
                                    let evidence=cortex_core::routing::evidence(db,&i.task,&root)?;
                                    if let Some(routes)=routing {
                                        routes.previews(&root,&arguments["plan"],&evidence)?
                                    } else {json!([])}
                                }else{json!([])};
                                lifecycle::plan::accept_submission_tx(db,&i.task,&c.channel_id,key,&arguments,&hints,reopened_inputs.as_ref())
                            },
                            "owner_decision_retry" if i.role == "coordinator"
                                && i.stage.as_deref() == Some(lifecycle::obstacles::DECISION_STAGE) => {
                                lifecycle::obstacles::coordinator_retry_decision_tx(db, &i.task, &c.channel_id, key, &arguments)
                            }
                            "handoff_retry" if i.role == "coordinator" && i.stage.as_deref() == Some("handoff") => {
                                lifecycle::obstacles::coordinator_handoff_retry_tx(db, &i.task, &c.channel_id, key, &arguments)
                            }
                            "user_question_request" | "worker_question_resolve" if i.role == "coordinator"
                                && i.stage.as_deref() == Some(lifecycle::obstacles::DECISION_STAGE)
                                && arguments["worker_question_ref"].is_string() => {
                                waits::question_consultation::resolve(db, &i.task, &c.channel_id, key, &name, &arguments)
                            }
                            "user_question_request" if i.role == "coordinator"
                                && i.stage.as_deref() == Some(lifecycle::obstacles::DECISION_STAGE) => {
                                // Only a declared, genuine owner decision reaches the owner.
                                let authored = lifecycle::obstacles::decision_question_is_authored(db, &i.task, &c.channel_id)
                                    .unwrap_or(false);
                                (if authored { lifecycle::owner_gate::require_request(&arguments) } else { Ok(()) })
                                    .and_then(|()| {
                                    lifecycle::obstacles::ask_decision_with_language_tx(
                                        db, &i.task, &c.channel_id, key, &arguments, display_in_task_language,
                                    )
                                })
                            }
                            "user_question_request" if i.role == "coordinator" => {
                                lifecycle::owner_gate::require_request(&arguments).and_then(|()| {
                                    lifecycle::skill_proposals::request(db, &root, &i.task, &c.channel_id, key, &arguments)
                                })
                            }
                            "verification_submit" if i.role=="coordinator" => lifecycle::reconciliation::submit_verification_tx(db,&i.task,&c.channel_id,key,&arguments),
                            "replan_request" | "scope_request" | "escalation_request" => lifecycle::domain::propose_replan_tx(db,&i.task,&c.channel_id,key,&name,&arguments),
                            "answer_submit" if i.role == "coordinator" => {
                                if let Some(evidence) = answer_evidence.as_mut() {
                                    crate::native_change_set::bind_task_files_tx(db, &execution_root, &i.task, evidence)?;
                                }
                                gap_reply(db, &i.task, &arguments, lifecycle::reconciliation::submit_answer_tx(db,&i.task,&c.channel_id,key,&arguments,answer_evidence.as_ref()))
                            }
                            _ => Err(CoreError::Refused("tool_refused")),
                        }
                    })
                    .map_err(tool_error)?,
            )
            .await;
            if let Some(source) = steering_source {
                match &value {
                    Err(
                        error @ (CoreError::Refused(_)
                        | CoreError::PlanOutcomeLimit { .. }
                        | CoreError::IndirectRequiredReport { .. }
                        | CoreError::PlanContextLimit { .. }
                        | CoreError::VerificationEntries { .. }),
                    ) => {
                        let code = error.code();
                        let c = self.credential.clone();
                        let expected = channel.clone();
                        receive(
                            self.executor
                                .write_channel_receipt(c, move |db, c, i| {
                                    if !same(i, &expected) {
                                        return Err(CoreError::Refused("channel_identity_changed"));
                                    }
                                    lifecycle::steering::record_amendment_refusal_tx(
                                        db,
                                        i,
                                        &c.channel_id,
                                        &source,
                                        code,
                                    )
                                })
                                .map_err(tool_error)?,
                        )
                        .await
                        .map_err(tool_error)?;
                    }
                    Ok(receipt) if receipt["changed"] == true => {
                        crate::native_pipeline::publish(&self.executor, &channel.task, None).await;
                    }
                    _ => {}
                }
            }
            let value = match value {
                Err(CoreError::Refused("reopened_execution_inputs_unavailable")) => {
                    return Ok(crate::native_tool_errors::reply(
                        "reopened_execution_inputs_unavailable",
                    ));
                }
                Err(error @ CoreError::WorkerRetryLimit(_)) => {
                    if outcome_relief {
                        self.record_plan_refusal(&channel.task, error.code()).await;
                    }
                    return crate::native_tool_errors::outcome(Err(error));
                }
                Err(
                    error @ (CoreError::QuestionState { .. }
                    | CoreError::PlanOutcomeLimit { .. }
                    | CoreError::IndirectRequiredReport { .. }
                    | CoreError::PlanContextLimit { .. }
                    | CoreError::VerificationEntries { .. }),
                ) => {
                    return crate::native_tool_errors::outcome(Err(error));
                }
                Err(CoreError::Refused("owner_decision_prior_answer_incomplete")) => {
                    return Ok(crate::native_tool_errors::reply(
                        "owner_decision_prior_answer_incomplete",
                    ))
                }
                Err(CoreError::Refused(
                    code @ ("plan_outcome_dropped"
                    | "plan_outcome_statement_required"
                    | "plan_outcome_uncovered"
                    | "plan_outcome_unknown"
                    | "plan_outcome_deferral_conflict"
                    | "plan_outcome_deferral_reason_required"),
                )) if outcome_plan.is_some() => {
                    let i = self.identity(true).await?;
                    if outcome_relief {
                        self.record_plan_refusal(&i.task, code).await;
                    }
                    let plan = outcome_plan.unwrap_or_default();
                    let c = self.credential.clone();
                    let expected = channel.clone();
                    let reply = receive(self.executor.write(move |db| {
                        let current = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
                        if !same(&current, &expected) {
                            return Err(CoreError::Refused("channel_identity_changed"));
                        }
                        // The same outcomes refused again and again are kept by the runtime
                        // instead of spinning (`refused_outcomes_tx`).
                        if outcome_relief && code == "plan_outcome_dropped" {
                            if let Some(value) = lifecycle::plan::refused_outcomes_tx(db, &i.task, &c.channel_id, &outcome_key, &plan)? {
                                return Ok(json!({"content":[{"type":"text","text":value.to_string()}],"structuredContent":value,"isError":false}));
                            }
                        }
                        outcome_refusal(db, &i.task, code, &plan, outcome_relief)
                    }).map_err(tool_error)?)
                        .await.map_err(tool_error)?;
                    return Ok(reply);
                }
                Err(error)
                    if targeted_steering
                        && matches!(
                            error.code(),
                            "active_plan_changed"
                                | "active_plan_duplicate_change"
                                | "active_plan_unknown_task"
                                | "active_plan_node_already_claimed"
                                | "active_plan_outcome_already_exists"
                                | "plan_outcome_uncovered"
                                | "plan_outcome_unknown"
                                | "plan_outcome_deferral_conflict"
                                | "plan_outcome_deferral_reason_required"
                                | "dependency_cycle"
                                | "unknown_dependency"
                        ) =>
                {
                    return Ok(content_refusal("steering amendment", error, None))
                }
                // A refused plan counts toward the repeated-refusal escalation trigger.
                Err(error)
                    if outcome_relief
                        && channel.role == "coordinator"
                        && crate::native_route_request::counts_as_plan_refusal(error.code()) =>
                {
                    self.record_plan_refusal(&channel.task, error.code()).await;
                    return Err(tool_error(error));
                }
                other => other.map_err(tool_error)?,
            };
            if synthesis || value["isError"] == true {
                return Ok(value);
            }
            Ok(
                json!({"content":[{"type":"text","text":value.to_string()}],"structuredContent":value,"isError":false}),
            )
        }
    }
}
/// A Core failure inside an authenticated tool call keeps its precise code.
fn tool_error(error: CoreError) -> Error {
    Error::Refused(error.code())
}
#[cfg(test)]
mod verification_refusal_tests {
    use super::*;

    #[test]
    fn preflight_reply_names_entries_and_retains_recorded_flag() {
        let plan = json!({"tasks":[{"id":"w","role":"general","objective":"work","dependencies":[],"scope":["src"],"model":"auto","competencies":["backend"],"delivers":["work"]}],
            "outcomes":[{"id":"work","statement":"Work is done"}],
            "verification":[["test","-f","private"],["grep","-q","secret","private"],["sh","-c","cargo test && cargo check"],["echo","secret"]]});
        let error = lifecycle::plan::validate(&plan).unwrap_err();
        let reply = content_refusal("plan", error, Some(&plan));
        assert_eq!(reply["structuredContent"]["field"], "plan.verification[2]");
        assert_eq!(reply["structuredContent"]["recorded"], false);
        assert_eq!(
            reply["structuredContent"]["failures"],
            json!([
                {"index":2,"reason":"verification_compound_command"},
                {"index":3,"reason":"verification_trivial_command"}
            ])
        );
        assert!(!reply.to_string().contains("secret"));
        let text: Value =
            serde_json::from_str(reply["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(text, reply["structuredContent"]);
    }

    /// Each `plan_outcome_verification_order` branch names its own field, outcome
    /// ids and correction in the coordinator-facing reply.
    #[test]
    fn verification_order_refusal_names_the_failing_condition() {
        let refused = |plan: &Value| {
            let error = lifecycle::plan::validate(plan).unwrap_err();
            assert_eq!(error.code(), "plan_outcome_verification_order");
            let reply = content_refusal("plan", error, Some(plan));
            let text: Value =
                serde_json::from_str(reply["content"][0]["text"].as_str().unwrap()).unwrap();
            assert_eq!(text, reply["structuredContent"]);
            assert_eq!(reply["structuredContent"]["recorded"], false);
            reply["structuredContent"].clone()
        };
        let mut plan = json!({
            "verification":[["cargo","test","-p","x"]],
            "verification_requires_outcomes":[],
            "outcomes":[
                {"id":"prepare","statement":"The changes are prepared","deferred":"A later plan prepares them"},
                {"id":"publish","statement":"The artifact is published",
                    "deferred":"Requires a verified artifact","after_verification":true}
            ],
            "tasks":[{"id":"n","role":"general","objective":"Inspect the artifact",
                "dependencies":[],"scope":["src"],"competencies":["operations"]}]
        });
        // Zero current deliveries while an outcome waits for verification.
        let body = refused(&plan);
        assert_eq!(body["reason"], "no_current_delivery");
        assert_eq!(body["field"], "plan.tasks[].delivers");
        assert_eq!(body["outcome_ids"], json!(["publish"]));
        let message = body["message"].as_str().unwrap();
        assert!(message.contains("no_current_delivery"), "{message}");
        assert!(message.contains("delivers"), "{message}");
        // A deferred outcome that is also a verification prerequisite.
        plan["outcomes"][0]
            .as_object_mut()
            .unwrap()
            .remove("deferred");
        plan["tasks"][0]["delivers"] = json!(["prepare"]);
        plan["verification_requires_outcomes"] = json!(["prepare", "publish"]);
        let body = refused(&plan);
        assert_eq!(body["reason"], "deferred_outcome_required_by_verification");
        assert_eq!(body["field"], "plan.verification_requires_outcomes");
        assert_eq!(body["outcome_ids"], json!(["publish"]));
        assert_eq!(
            body["conflicting_fields"],
            json!([
                "plan.outcomes[].after_verification",
                "plan.verification_requires_outcomes"
            ])
        );
        plan["verification_requires_outcomes"] = json!(["prepare"]);
        assert!(lifecycle::plan::validate(&plan).is_ok());
    }
}

/// A plan or verification the runtime refuses before recording anything is a correctable
/// content error, not an authority failure: the coordinator gets the exact code and submits
/// a corrected proposal instead of giving up on `authority_refused`.
fn content_refusal(what: &str, error: CoreError, plan: Option<&Value>) -> Value {
    let field = if what == "plan" {
        "plan.verification"
    } else {
        "verification"
    };
    if let Some(mut reply) = crate::native_tool_errors::verification_detail(&error, field) {
        reply["structuredContent"]["recorded"] = json!(false);
        reply["content"][0]["text"] = json!(reply["structuredContent"].to_string());
        return reply;
    }
    if let Some(reply) = crate::native_tool_errors::core_detail(&error) {
        return reply;
    }
    let code = error.code();
    if code == "reopened_execution_inputs_unavailable" {
        return crate::native_tool_errors::reply(code);
    }
    if code == "native_verification_sandbox_unavailable" {
        let value = json!({"code":code,"recorded":false,"message":format!("No {what} was recorded. The runtime could not launch its confined verification probe. Changing the verification program does not restore that environment. Report the infrastructure failure and use a supported read-only answer only if you already have sufficient evidence.")});
        return json!({"content":[{"type":"text","text":value.to_string()}],"structuredContent":value,"isError":true});
    }
    let hint = match code {
        "verification_trivial_command" => " A verification command only prints, reads, lists or searches (echo, cat, ls, a grep or rg without -q, find, true, read-only git and the like), so its exit status cannot prove the work. Use the project's documented check (test runner, build, linter, type checker) or another command that exits nonzero when the result is wrong; a file test (test -f path, [ -s path ]) or a quiet search (grep -q pattern path) is such a check.",
        "verification_compound_command" => " A verification command is one inline shell script that chains several checks, and one receipt verifies one check. List each check as its own argv in the verification array (for example [\"npx\",\"tsc\",\"--noEmit\"] and [\"npx\",\"vitest\",\"run\"]); setup (umask, cd, export, set) may stay in front of a single check.",
        "verification_executable_unavailable" => " A verification program was not found on the command search path that worker commands and the final verifier use (the project's own tool directories, then the owner's PATH); use a program that is installed there.",
        "worker_requires_coordinator_sprint_read" => " Read the sprint result as coordinator. Give the worker the verified facts and source references in its objective, or name project files it can already read within its assignment.",
        "read_only_scope_not_writable" => " A read-only step names a path that does not exist and that no dependent writer creates.",
        "plan_outcomes_required" | "invalid_plan_outcome" => " plan.outcomes lists every required result of the original goal and the owner's messages, each with a unique id and a statement in the owner's terms.",
        "plan_outcome_uncovered" => " Every outcome needs a task that lists its id in delivers, or deferred with the reason a later plan delivers it.",
        "plan_outcome_unknown" => " A task's delivers names an id that plan.outcomes does not define.",
        "plan_outcome_deferral_conflict" => " An outcome a task delivers is not deferred as well.",
        "plan_outcome_deferral_reason_required" => " A deferred outcome needs a concrete reason.",
        "active_plan_changed" => " This proposal was based on an older plan. Read the current task context before attempting another amendment.",
        "active_plan_duplicate_change" => " Change each step at most once; do not both cancel and update it.",
        "active_plan_unknown_task" => " Cancel only a task present in the current editable plan.",
        "active_plan_node_already_claimed" => " Leave the claimed step in place. Add follow-up work instead.",
        "plan_scope_missing_parent" => " A concrete write scope names a path with a missing parent directory. Include each required parent in that step's scope or add a dependency on an earlier writing step that can create it.",
        "active_plan_outcome_already_exists" => " Do not add an existing outcome again. Reference its id from the task that delivers it.",
        _ => "",
    };
    let mut value = json!({
        "code": code,
        "recorded": false,
        "message": format!("No {what} was recorded ({code}).{hint} Correct the proposal and submit it again."),
        "next": crate::native_tool_errors::SILENT_RETRY,
    });
    if code == "worker_requires_coordinator_sprint_read" {
        value["field"] = json!("plan.tasks.objective");
    }
    // The items to fix, named (uncovered, unknown_delivers, ...), like the outcome refusals.
    if let (Some(plan), true) = (
        plan,
        matches!(
            code,
            "plan_outcome_uncovered"
                | "plan_outcome_unknown"
                | "plan_outcome_deferral_conflict"
                | "plan_outcome_deferral_reason_required"
        ),
    ) {
        if let (Some(extra), Some(fields)) = (
            lifecycle::plan::outcome_diagnosis(plan).as_object(),
            value.as_object_mut(),
        ) {
            fields.extend(extra.clone());
            fields.insert("field".into(), json!("plan.outcomes"));
        }
    }
    if code == "plan_scope_missing_parent" {
        value["field"] = json!("plan.tasks.scope");
    }
    // The verification-order condition that failed, its field and outcome ids.
    if let (Some(plan), "plan_outcome_verification_order") = (plan, code) {
        let diagnosis = lifecycle::plan::verification_order_diagnosis(plan);
        if let Some(correction) = diagnosis["correction"].as_str() {
            value["message"] = json!(format!(
                "No {what} was recorded ({code}: {}). {correction} Correct the proposal and submit it again.",
                diagnosis["reason"].as_str().unwrap_or_default()
            ));
        }
        if let (Some(extra), Some(fields)) = (diagnosis.as_object(), value.as_object_mut()) {
            fields.extend(extra.clone());
        }
    }
    json!({"content":[{"type":"text","text":value.to_string()}],"structuredContent":value,"isError":true})
}
/// The correctable reply to a plan refused for its goal outcomes: the outcomes of the
/// plan in force it must still carry, verbatim, or the id-only references that name
/// none of them. Read after the refused write, so nothing was recorded.
fn outcome_refusal(
    db: &rusqlite::Connection,
    task: &str,
    code: &'static str,
    plan: &Value,
    ordinary: bool,
) -> CoreResult<Value> {
    let previous = if ordinary && code == "plan_outcome_dropped" {
        lifecycle::plan::outcome_retention_baseline(db, task, plan)?
    } else {
        db.query_row(
            "SELECT plan_json FROM runtime_tasks WHERE task_id=?",
            [task],
            |r| r.get::<_, Option<String>>(0),
        )?
        .and_then(|p| serde_json::from_str(&p).ok())
    };
    let value = if matches!(
        code,
        "plan_outcome_uncovered"
            | "plan_outcome_unknown"
            | "plan_outcome_deferral_conflict"
            | "plan_outcome_deferral_reason_required"
    ) {
        let mut value = lifecycle::plan::outcome_diagnosis(plan);
        value["code"] = json!(code);
        value["recorded"] = json!(false);
        value["field"] = json!("plan.outcomes");
        value["message"] = json!("Nothing was recorded. The plan's outcomes and tasks disagree: uncovered lists outcomes that no task delivers and the plan does not defer, unknown_delivers lists delivers ids that no outcome defines (defined_outcome_ids lists the ids), delivered_and_deferred lists outcomes that are both, deferral_reason_missing lists deferred outcomes without a reason. Fix exactly these items and submit the corrected plan again now.");
        value
    } else if code == "plan_outcome_statement_required" {
        json!({"code":code,"recorded":false,"field":"plan.outcomes",
            "unknown_outcome_ids":lifecycle::plan::unknown_references(previous.as_ref(), plan),
            "plan_outcomes":previous.as_ref().and_then(lifecycle::plan::stored_outcomes)
                .map(|o| o.iter().map(lifecycle::plan::verbatim).collect::<Vec<_>>()),
            "message":"Nothing was recorded. An outcome without a statement refers to an outcome of the plan in force by its id, and these ids name none (plan_outcomes lists the plan in force). Give a new outcome its statement in the owner's terms, then submit again."})
    } else {
        json!({"code":code,"recorded":false,"field":"plan.outcomes",
            "missing_outcomes":previous.as_ref().map(|p| lifecycle::plan::dropped_outcomes(p, plan)).unwrap_or_default(),
            "message":"Nothing was recorded. The plan in force names these goal outcomes and the proposed revision drops or rewords them (missing_outcomes, verbatim). Keep each with its exact id and statement, or send only {\"id\":...} (plus deferred when no task delivers it) and the runtime fills the recorded statement. Put repairs in task objectives for the existing outcomes. Submit the corrected plan again now; after three identical refusals the runtime keeps the missing outcomes itself (deferred, still owed)."})
    };
    let mut value = value;
    // Outcomes the plan in force's approved review already delivered need no delivering
    // task: the exact pairs a replacement plan may carry forward.
    if code == "plan_outcome_uncovered" {
        let carryable = lifecycle::plan::carry_forward_candidates(db, task)?;
        if !carryable.is_empty() {
            value["carry_forward_available"] = json!(carryable
                .iter()
                .map(|c| json!({"id":c["id"],"report_ref":c["report_ref"]}))
                .collect::<Vec<_>>());
            value["carry_forward_hint"] = json!("An outcome listed in carry_forward_available was approved as delivered by the independent review of the plan in force: put its id and report_ref in plan.carried_outcomes instead of a task's delivers, and list in delivers only the work this plan newly assigns.");
        }
    }
    value["next"] = json!(crate::native_tool_errors::SILENT_RETRY);
    Ok(
        json!({"content":[{"type":"text","text":value.to_string()}],"structuredContent":value,"isError":true}),
    )
}
fn engine_error_to_core(_: Error) -> CoreError {
    CoreError::Refused("invalid_native_tool")
}

#[cfg(test)]
mod outcome_feedback_tests;

/// Called only after channel identity, coordinator role and schema validation.
/// Content errors are correctable before publication.
fn synthesis_reply(
    db: &rusqlite::Transaction<'_>,
    task: &str,
    arguments: &Value,
) -> CoreResult<Value> {
    gap_reply(
        db,
        task,
        arguments,
        lifecycle::reconciliation::submit_synthesis_tx(db, task, arguments),
    )
}
/// `synthesis_submit` and `answer_submit` share their disclosure refusals; both
/// are refused before any mutation and return the current gap names.
fn gap_reply(
    db: &rusqlite::Transaction<'_>,
    task: &str,
    arguments: &Value,
    submitted: CoreResult<Value>,
) -> CoreResult<Value> {
    let (value, is_error) = match submitted {
        Ok(value) => (value, false),
        Err(CoreError::CompletionGap {
            code: "outcome_provider_unconfirmed",
            detail,
        }) => (
            json!({
                "code":"outcome_provider_unconfirmed",
                "recorded":false,
                "outcome_gaps":detail["outcome_gaps"],
                "message":"The listed outcomes need a current provider confirmation before they can be reported as done. Read the retained issue action state in the current plan context."
            }),
            true,
        ),
        Err(CoreError::Refused("sprint_plan_completion_required")) => (
            json!({
                "code":"sprint_plan_completion_required",
                "recorded":false,
                "message":"Submit the sprint plan with sprint_plan_submit using the study evidence. Once its newest submission passes independent review and verification, submit the synthesis."
            }),
            true,
        ),
        Err(CoreError::Refused("answer_project_revision_changed")) => (
            json!({
                "code":"answer_project_revision_changed",
                "recorded":false,
                "message":"The checkout or files bound to the review changed after it was recorded. Use the retained reports and the owner's latest input to propose a fresh, scoped plan with verification of the current checkout. Do not repeat the answer against the old review."
            }),
            true,
        ),
        Err(CoreError::SynthesisCheckNames {
            code,
            missing,
            unknown,
        }) => {
            // Disclosure validation runs first. Report outcome omissions in
            // this same reply so a second correction turn is unnecessary.
            let mut detail = lifecycle::reconciliation::final_outcome_diagnosis(
                db,
                task,
                &arguments["outcomes"],
            )?;
            detail["code"] = json!(code);
            detail["recorded"] = json!(false);
            detail["required_not_verified"] = json!(missing);
            detail["unrecognized_not_verified"] = json!(unknown);
            detail["next"] = json!(crate::native_tool_errors::SILENT_RETRY);
            // The missing set can alternate on each retry if the coordinator
            // replaces its whole list. Only synthesis uses exactly gaps():
            // answers may also require failed node IDs or ignore a prior pass.
            if lifecycle::domain::task_tx(db, task)?.0 == cortex_core::TaskState::Reconciling {
                let all = lifecycle::reconciliation::gaps(db, task)?;
                let names = all.into_values().collect::<Vec<_>>();
                // Never present a clipped set as the full target.
                if serde_json::to_writer(&mut [0u8; 4096][..], &names).is_ok() {
                    detail["all_required_not_verified"] = json!(names);
                } else {
                    detail["all_required_not_verified_omitted_count"] = json!(names.len());
                }
            }
            detail["message"] = json!("Nothing was recorded. Resubmit one complete not_verified array. Keep the recognized entries from your last call, remove unrecognized_not_verified and add every required_not_verified item (only the missing names). Include all_required_not_verified together when provided, each exact name in a separate item with a concrete blocker. Correct missing or unknown outcome IDs and cite evidence for each ID in missing_evidence_for.");
            (detail, true)
        }
        Err(CoreError::Refused(
            code @ ("completion_goal_not_met"
            | "final_outcomes_required"
            | "final_outcome_unknown"
            | "final_outcome_evidence_required"
            | "invalid_final_outcomes"),
        )) => {
            let mut detail = lifecycle::reconciliation::final_outcome_diagnosis(
                db,
                task,
                &arguments["outcomes"],
            )?;
            detail["code"] = json!(code);
            detail["recorded"] = json!(false);
            if code == "completion_goal_not_met" {
                detail["message"] = json!("Nothing was recorded: the original goal is not met, so the task cannot finish. Do not synthesize unfinished work. Continue now: call replan_request and then submit a plan whose tasks deliver every outcome that is not done (keep every outcome and the unresolved verification commands), or, when only the owner can decide (for example whether to close the task as is), ask with user_question_request.");
            } else {
                detail["next"] = json!(crate::native_tool_errors::SILENT_RETRY);
                detail["message"] = json!("Nothing was recorded. Add missing_outcome_ids, remove unknown_outcome_ids and keep each ID once. For each ID in missing_evidence_for, state the observed result and cite its retained report, verified check or delivered artifact. For an older plan without IDs, list the original goal's required results. Continue unfinished work.");
            }
            (detail, true)
        }
        Err(CoreError::Refused("not_verified_not_a_check")) => (
            json!({
                "code":"not_verified_not_a_check",
                "recorded":false,
                "message":"Nothing was recorded. not_verified lists only recorded checks and runtime limits that did not pass, by their exact names. Unfinished work (a deliverable not made, a step not done) is not a check gap: it is a not_done outcome, and the work continues with replan_request instead of a final result."
            }),
            true,
        ),
        Err(CoreError::Refused("synthesis_disclosure_in_text")) => (
            json!({
                "code":"synthesis_disclosure_in_text",
                "recorded":false,
                "next":crate::native_tool_errors::SILENT_RETRY,
                "message":"Nothing was recorded. Put verification-gap disclosures only in not_verified and remove the duplicate disclosure section from text, then submit the corrected proposal."
            }),
            true,
        ),
        Err(error) => return Err(error),
    };
    Ok(json!({"content":[{"type":"text","text":value.to_string()}],
        "structuredContent":value,"isError":is_error}))
}
pub(super) mod display_language {
    use serde_json::{json, Value};

    use crate::native_publication_language::{mismatch_from, quotation_after};

    /// Bound the unclassified tail. Ordinary narration flushes at sentence, line,
    /// message and tool boundaries; a line inside an open inline quotation waits for
    /// the quotation to close, up to this bound. A worker's English narration is
    /// visible on its own activity surface; the coordinator uses the owner-selected
    /// language.
    const MAX_TAIL: usize = 4096;
    /// Bound the coordinator prose withheld for one correction request. Mismatched
    /// prose beyond it is shown unchanged instead of being held.
    pub(crate) const MAX_HELD: usize = 8192;

    pub(crate) struct Stream {
        language: &'static str,
        identity: Option<(Value, Value)>,
        pending: String,
        chunks: Vec<usize>,
        at_line_start: bool,
        fence: Option<(u8, usize)>,
        /// The closing delimiter of an inline quotation still open across segments.
        quote: Option<String>,
        /// The owner's coordinator chat: mismatched prose is withheld for one
        /// correction instead of being dropped, and is never lost.
        coordinator: bool,
        held: Vec<Value>,
        held_bytes: usize,
        correcting: bool,
        /// Stage correction text until end_turn; never publish a partial reply or prompt echo.
        replacement: Option<Vec<Value>>,
        line_has_text: bool,
    }

    impl Stream {
        /// Worker narration: prose that is not English is not shown.
        pub(crate) fn new(language: &'static str) -> Self {
            Self {
                language,
                identity: None,
                pending: String::new(),
                chunks: Vec::new(),
                at_line_start: true,
                fence: None,
                quote: None,
                coordinator: false,
                held: Vec::new(),
                held_bytes: 0,
                correcting: false,
                replacement: None,
                line_has_text: false,
            }
        }

        /// The owner's coordinator chat in the selected language: mismatched prose is
        /// withheld for one correction request (see [`Stream::begin_correction`]).
        pub(crate) fn coordinator(language: &'static str) -> Self {
            Self {
                coordinator: true,
                ..Self::new(language)
            }
        }

        /// Start the turn's single correction: take the withheld prose and its
        /// original updates. Stage the reply separately until its stop reason is known.
        pub(crate) fn begin_correction(&mut self) -> Option<(String, Vec<Value>)> {
            if self.correcting || self.held.is_empty() {
                return None;
            }
            self.correcting = true;
            self.replacement = Some(Vec::new());
            self.held_bytes = 0;
            let held = std::mem::take(&mut self.held);
            let text = held
                .iter()
                .filter_map(|v| v["update"]["content"]["text"].as_str())
                .collect();
            Some((text, held))
        }

        /// The withheld prose unchanged, when no correction can be requested.
        pub(crate) fn release(&mut self) -> Vec<Value> {
            self.correcting = true;
            self.held_bytes = 0;
            std::mem::take(&mut self.held)
        }

        pub(crate) fn take_restatement(
            &mut self,
            stop: Option<&str>,
            tripped: bool,
        ) -> Option<Vec<Value>> {
            let updates = self.replacement.take()?;
            if stop != Some("end_turn") || tripped {
                return None;
            }
            let text: String = updates
                .iter()
                .filter_map(|v| v["update"]["content"]["text"].as_str())
                .collect();
            let marker = crate::native_instructions::CHAT_LANGUAGE_CORRECTION;
            (!text.trim().is_empty() && !text.contains(marker) && !marker.starts_with(text.trim()))
                .then_some(updates)
        }

        pub(crate) fn push(&mut self, params: Value) -> Vec<Value> {
            let update = &params["update"];
            let text = (update["sessionUpdate"] == "agent_message_chunk"
                && update["content"]["type"] == "text")
                .then(|| update["content"]["text"].as_str())
                .flatten();
            let Some(text) = text else {
                let mut visible = if matches!(
                    update["sessionUpdate"].as_str(),
                    Some("tool_call" | "tool_call_update")
                ) {
                    self.finish()
                } else {
                    Vec::new()
                };
                visible.push(params);
                return visible;
            };
            let identity = (params["sessionId"].clone(), update["messageId"].clone());
            let mut visible = Vec::new();
            if self.identity.as_ref() != Some(&identity) {
                visible.extend(self.finish());
                self.identity = Some(identity);
            }
            if self.correcting {
                if text.len() > MAX_HELD - self.held_bytes {
                    self.replacement = None;
                } else if self.replacement.is_some() && !text.is_empty() {
                    let message = self.message(text.to_owned());
                    self.held_bytes += text.len();
                    self.replacement.as_mut().unwrap().push(message);
                }
                return visible;
            }
            let mut chunk = 0;
            for character in text.chars() {
                let sentence = character.is_whitespace()
                    && self.pending.ends_with(['.', '?', '!'])
                    && !self.pending.trim_start().starts_with('>')
                    && quotation_after(&self.pending, self.quote.clone(), self.line_has_text)
                        .is_none();
                self.pending.push(character);
                chunk += character.len_utf8();
                let code = self.fence.is_some() || self.fence_marker().is_some();
                // A line break inside an open inline quotation does not end the segment.
                let line = character == '\n'
                    && (code
                        || quotation_after(&self.pending, self.quote.clone(), self.line_has_text)
                            .is_none());
                if line || self.pending.len() >= MAX_TAIL || (sentence && !code) {
                    self.chunks.push(std::mem::take(&mut chunk));
                    self.flush(character == '\n', &mut visible);
                }
            }
            if chunk != 0 {
                self.chunks.push(chunk);
            }
            visible
        }

        pub(crate) fn finish(&mut self) -> Vec<Value> {
            if self.identity.is_none() {
                return Vec::new();
            }
            let mut visible = Vec::new();
            self.flush(false, &mut visible);
            self.identity = None;
            self.at_line_start = true;
            self.fence = None;
            self.quote = None;
            self.line_has_text = false;
            visible
        }

        fn fence_marker(&self) -> Option<(u8, usize, &str)> {
            if !self.at_line_start {
                return None;
            }
            let line = self.pending.trim_start();
            let marker = line
                .as_bytes()
                .first()
                .copied()
                .filter(|b| matches!(b, b'`' | b'~'))?;
            let width = line.bytes().take_while(|b| *b == marker).count();
            (width >= 3).then(|| (marker, width, &line[width..]))
        }

        fn flush(&mut self, newline: bool, visible: &mut Vec<Value>) {
            if self.pending.is_empty() {
                return;
            }
            let marker = self.fence_marker();
            let mut code = self.fence.is_some();
            if let Some((mark, width, rest)) = marker {
                match self.fence {
                    Some((open_mark, open_width))
                        if mark == open_mark && width >= open_width && rest.trim().is_empty() =>
                    {
                        self.fence = None;
                    }
                    None if mark == b'~' || !rest.contains('`') => {
                        self.fence = Some((mark, width));
                        code = true;
                    }
                    _ => {}
                }
            }
            self.at_line_start = newline;
            let mismatch = if code {
                self.quote = None;
                false
            } else {
                let mut open = self.quote.take();
                let mismatch =
                    mismatch_from(self.language, &self.pending, &mut open, self.line_has_text);
                self.quote = open;
                mismatch
            };
            self.line_has_text = match self.pending.rsplit_once('\n') {
                Some((_, tail)) => !tail.trim().is_empty(),
                None => self.line_has_text || !self.pending.trim().is_empty(),
            };
            let mut offset = 0;
            let mut segment = Vec::with_capacity(self.chunks.len());
            for &length in &self.chunks {
                segment.push(self.message(self.pending[offset..offset + length].to_owned()));
                offset += length;
            }
            let shown = !mismatch
                || self.correcting
                || (self.coordinator && self.held_bytes + self.pending.len() > MAX_HELD);
            if shown {
                visible.extend(segment);
            } else if self.coordinator {
                self.held_bytes += self.pending.len();
                self.held.extend(segment);
            }
            self.pending.clear();
            self.chunks.clear();
        }

        fn message(&self, text: String) -> Value {
            let (session, id) = self
                .identity
                .as_ref()
                .expect("pending text has an identity");
            let mut update = json!({"sessionUpdate":"agent_message_chunk",
                "content":{"type":"text","text":text}});
            if !id.is_null() {
                update["messageId"] = id.clone();
            }
            json!({"sessionId":session,"update":update})
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn shown(updates: &[Value]) -> String {
            updates
                .iter()
                .filter_map(|v| v["update"]["content"]["text"].as_str())
                .collect()
        }

        #[test]
        fn worker_narration_in_another_language_is_not_shown() {
            let mut stream = Stream::new("en");
            assert!(stream
                .push(chunk("one", "Проверьте отчёт и выберите вариант."))
                .is_empty());
            assert!(stream.finish().is_empty());
            assert!(stream.begin_correction().is_none());
            assert!(stream.release().is_empty());
        }

        #[test]
        fn mismatched_coordinator_prose_is_withheld_for_one_correction_and_the_restatement_is_shown(
        ) {
            for (language, text, restated) in [
                (
                    "ru",
                    "Please review the report.",
                    "Проверьте, пожалуйста, отчёт.",
                ),
                (
                    "en",
                    "Проверьте отчёт и выберите вариант.",
                    "Please review the report and choose an option.",
                ),
            ] {
                let mut stream = Stream::coordinator(language);
                assert!(stream.push(chunk("one", text)).is_empty());
                let tool = json!({"sessionId":"wire","update":{"sessionUpdate":"tool_call"}});
                assert_eq!(stream.push(tool.clone()), vec![tool]);
                assert!(stream.push(chunk("two", text)).is_empty());
                assert!(stream.finish().is_empty());
                // One correction request carries the withheld prose, exactly as written.
                let (withheld, originals) = stream.begin_correction().unwrap();
                assert_eq!(withheld, format!("{text}{text}"));
                assert_eq!(shown(&originals), withheld);
                assert!(originals
                    .iter()
                    .all(|v| v["update"]["messageId"].is_string()));
                let prompt =
                    crate::native_instructions::chat_language_correction(language, &withheld);
                assert!(prompt.starts_with(crate::native_instructions::CHAT_LANGUAGE_CORRECTION));
                assert!(prompt.ends_with(&withheld));
                // The restatement reaches the feed; no internal notice is ever shown.
                assert!(updates_not_visible_until_completed(&mut stream, restated));
                let updates = stream.take_restatement(Some("end_turn"), false).unwrap();
                assert_eq!(shown(&updates), restated);
                for notice in [
                    "Часть сообщения скрыта",
                    "Part of the message was withheld",
                    "correction",
                ] {
                    assert!(!shown(&updates).contains(notice));
                }
                // Bounded: no second correction in the same turn.
                assert!(stream.begin_correction().is_none());
            }
        }

        #[test]
        fn a_restatement_that_still_mismatches_is_shown_unchanged_without_another_correction() {
            let mut stream = Stream::coordinator("ru");
            assert!(stream
                .push(chunk("one", "Please review the report."))
                .is_empty());
            stream.finish();
            assert!(stream.begin_correction().is_some());
            assert!(updates_not_visible_until_completed(
                &mut stream,
                "Please review the attached report."
            ));
            let updates = stream.take_restatement(Some("end_turn"), false).unwrap();
            assert_eq!(shown(&updates), "Please review the attached report.");
            assert!(stream.begin_correction().is_none());
        }

        fn updates_not_visible_until_completed(stream: &mut Stream, text: &str) -> bool {
            stream.push(chunk("correction", text)).is_empty() && stream.finish().is_empty()
        }

        #[test]
        fn failed_display_corrections_keep_the_original() {
            let original = "Please review the report.";
            let echo = crate::native_instructions::chat_language_correction("ru", original);
            let oversized = "x".repeat(MAX_HELD);
            for (stop, tripped, parts) in [
                (Some("refusal"), false, vec!["Я не могу."]),
                (Some("max_tokens"), false, vec!["Проверьте"]),
                (None, false, vec!["Отчёт"]),
                (Some("end_turn"), true, vec!["Повтор"]),
                (Some("end_turn"), false, vec![&echo[..8], &echo[8..]]),
                (Some("end_turn"), false, vec![" "]),
                (Some("end_turn"), false, vec![oversized.as_str(), "x"]),
            ] {
                let mut stream = Stream::coordinator("ru");
                stream.push(chunk("one", original));
                stream.finish();
                let (_, held) = stream.begin_correction().unwrap();
                for part in parts {
                    assert!(stream.push(chunk("two", part)).is_empty());
                }
                assert!(stream.finish().is_empty());
                assert_eq!(
                    shown(&stream.take_restatement(stop, tripped).unwrap_or(held)),
                    original
                );
                assert!(stream.begin_correction().is_none());
            }
        }

        #[test]
        fn withheld_prose_is_released_unchanged_when_no_correction_can_be_requested() {
            let mut stream = Stream::coordinator("ru");
            let mut updates = stream.push(chunk("one", "Готово. Please review the report. "));
            updates.extend(stream.push(chunk("one", "Отчёт готов.")));
            updates.extend(stream.finish());
            assert_eq!(shown(&updates), "Готово. Отчёт готов.");
            let released = stream.release();
            assert_eq!(shown(&released), "Please review the report. ");
            assert!(released.iter().all(|v| v["update"]["messageId"] == "one"));
            assert!(stream.begin_correction().is_none());
            assert!(stream.release().is_empty());
        }

        #[test]
        fn withheld_prose_is_bounded_and_the_excess_is_shown() {
            let mut stream = Stream::coordinator("ru");
            let sentence = "Please review the report and choose the route before we continue.\n";
            let mut updates = Vec::new();
            let count = MAX_HELD / sentence.len() + 3;
            for _ in 0..count {
                updates.extend(stream.push(chunk("one", sentence)));
            }
            updates.extend(stream.finish());
            let (withheld, _) = stream.begin_correction().unwrap();
            assert!(withheld.len() <= MAX_HELD);
            assert_eq!(
                withheld.len() + shown(&updates).len(),
                sentence.len() * count
            );
            assert!(!shown(&updates).is_empty());
        }

        #[test]
        fn multiline_inline_quotations_stay_evidence_across_chunks_lines_and_bounded_flushes() {
            for (language, parts, prose) in [
                (
                    "ru",
                    vec![
                        "Цитата: «The tests passed and the rep",
                        "ort\nis ready for you",
                        " to review.»\n",
                        "Готово.",
                    ],
                    "Please review the report.",
                ),
                (
                    "ru",
                    vec![
                        "Цитата: “The tests passed.\n",
                        "The report ",
                        "is ready for you to review.” Готово.\n",
                    ],
                    "Please review the report.",
                ),
                (
                    "en",
                    vec![
                        "Quote: «Проверка завершена, и отчёт\n",
                        "готов для вашей ",
                        "проверки.» Done.\n",
                    ],
                    "Проверьте отчёт и выберите вариант.",
                ),
            ] {
                let mut stream = Stream::coordinator(language);
                let mut updates = Vec::new();
                for part in &parts {
                    updates.extend(stream.push(chunk("one", part)));
                }
                // Prose after the quotation is still checked.
                updates.extend(stream.push(chunk("one", &format!("\n{prose}"))));
                updates.extend(stream.finish());
                assert_eq!(
                    shown(&updates),
                    format!("{}\n", parts.concat()),
                    "{language}"
                );
                let (withheld, _) = stream.begin_correction().unwrap();
                assert_eq!(withheld, prose);
            }
            // A quotation longer than the tail bound is flushed in bounded segments
            // and every segment stays quoted evidence.
            let mut stream = Stream::coordinator("ru");
            let line = "The tests passed and the report is ready for you to review.\n";
            let mut text = String::from("Цитата: «");
            while text.len() < MAX_TAIL * 2 {
                text.push_str(line);
            }
            text.push_str("» Готово.");
            let mut updates = Vec::new();
            for piece in text.as_bytes().chunks(997) {
                updates.extend(stream.push(chunk("one", std::str::from_utf8(piece).unwrap())));
            }
            updates.extend(stream.finish());
            assert_eq!(shown(&updates), text);
            assert!(stream.begin_correction().is_none());
        }

        #[test]
        fn quotation_newline_at_tail_boundary() {
            for width in [MAX_TAIL - 1, MAX_TAIL, MAX_TAIL + 1] {
                let first = format!("«{}", "x".repeat(width - "«".len()));
                for (separator, quoted) in [("\n", true), ("\n \n", false)] {
                    let mut stream = Stream::coordinator("ru");
                    let text = format!("{first}{separator}Please review the report.»");
                    let mut visible = stream.push(chunk("one", &text));
                    visible.extend(stream.finish());
                    assert_eq!(shown(&visible) == text, quoted, "{width}");
                    assert_eq!(stream.begin_correction().is_none(), quoted);
                }
            }
        }

        #[test]
        fn mixed_chat_preserves_exact_quoted_evidence_across_chunks() {
            let mut stream = Stream::coordinator("ru");
            let parts = [
                "Задача в колонке Done. ",
                "Цитата: «The tests passed. ",
                "The report is ready.»\n",
                "> The tests passed. The report is ready.\n",
                "Итог готов. The report is ready and can be downloaded.",
            ];
            let mut updates = Vec::new();
            for part in parts {
                updates.extend(stream.push(chunk("one", part)));
            }
            updates.extend(stream.finish());
            assert_eq!(
                shown(&updates),
                format!("{}Итог готов. ", parts[..4].concat())
            );
            let (withheld, _) = stream.begin_correction().unwrap();
            assert_eq!(withheld, "The report is ready and can be downloaded.");
        }

        fn chunk(id: &str, text: &str) -> Value {
            json!({"sessionId":"wire","update":{"sessionUpdate":"agent_message_chunk",
                "messageId":id,"content":{"type":"text","text":text}}})
        }

        #[test]
        fn fenced_examples_remain_visible_and_following_prose_is_checked() {
            let mut stream = Stream::coordinator("ru");
            let mut updates = Vec::new();
            for text in [
                "``",
                "`text\n",
                "The checks finished and the dashboard is ready.\n",
                "```\n",
                "The import ",
                "was scheduled after all the checks finished.\n",
                "Готово. `result.json`",
            ] {
                updates.extend(stream.push(chunk("message", text)));
            }
            updates.extend(stream.finish());
            let shown: String = updates
                .iter()
                .filter_map(|v| v["update"]["content"]["text"].as_str())
                .collect();
            assert!(
                shown.contains("```text\nThe checks finished and the dashboard is ready.\n```"),
                "{shown}"
            );
            assert!(!shown.contains("Часть сообщения скрыта"), "{shown}");
            assert!(!shown.contains("The import"), "{shown}");
            assert!(shown.contains("Готово. `result.json`"), "{shown}");
            assert!(updates
                .iter()
                .all(|v| v["update"]["messageId"] == "message"));
            let (withheld, _) = stream.begin_correction().unwrap();
            assert_eq!(
                withheld,
                "The import was scheduled after all the checks finished.\n"
            );
        }
    }
}

/// Retain a diagnostic category only. Adapter notices may contain local paths
/// or configuration details and must never be merged into assistant text.
fn codex_notice(params: &Value, engine: EngineKind, session: &str) -> Option<&'static str> {
    let update = &params["update"];
    if engine != EngineKind::Codex
        || params["sessionId"] != session
        || update["sessionUpdate"] != "notice"
    {
        return None;
    }
    let title = update["title"].as_str()?;
    Some(
        if title.starts_with("This session was recorded with model ") {
            "resume_model_warning"
        } else if title.starts_with("Codex is ignoring ") {
            "ignored_configuration"
        } else if title == "Model rerouted" {
            "model_rerouted"
        } else {
            match update["severity"].as_str() {
                Some("warning") => "warning",
                Some("error") => "error",
                _ => "info",
            }
        },
    )
}

#[test]
fn codex_notice_is_distinct_from_coordinator_text() {
    let title = "Codex is ignoring 1 unrecognized configuration setting.";
    let mut params = json!({"sessionId":"s","update":{"sessionUpdate":"notice","severity":"warning","title":title,"description":"private path"}});
    assert_eq!(
        codex_notice(&params, EngineKind::Codex, "s"),
        Some("ignored_configuration")
    );
    assert_eq!(codex_notice(&params, EngineKind::Claude, "s"), None);
    assert_eq!(codex_notice(&params, EngineKind::Codex, "other"), None);
    params["update"]["title"] =
        json!("This session was recorded with model A but is resuming with B.");
    assert_eq!(
        codex_notice(&params, EngineKind::Codex, "s"),
        Some("resume_model_warning")
    );
    params["update"] = json!({"sessionUpdate":"agent_message_chunk","messageId":"m","content":{"type":"text","text":title}});
    assert_eq!(codex_notice(&params, EngineKind::Codex, "s"), None);
}

/// The degenerate-turn watchdog: rules over the agent text one turn streams, measured
/// against retained production sessions. Ordinary messages stay far from every bound
/// (largest ordinary message 4,748 characters, one legitimate consultant message
/// 13,121; largest repeated-shingle share 0.045), while the degenerate turns observed
/// echoed the runtime's own prompt text, looped on the same few words, or streamed
/// tens of kilobytes without acting.
/// Claude's installed ACP adapter identifies its fallback MCP startup notice
/// explicitly when this host offers no rich notice capability. Normalize it
/// before inspecting model prose. Keep the typed status, never its CLI hint.
pub(super) fn normalize_mcp_notice(
    mut params: Value,
    engine: EngineKind,
    language: &str,
) -> Option<Value> {
    if let Some(meta) = params
        .get_mut("update")
        .and_then(|u| u.get_mut("_meta"))
        .and_then(Value::as_object_mut)
    {
        meta.remove("cortexMcpServerStatus");
    }
    let update = &params["update"];
    let meta = &update["_meta"]["claudeCode"];
    if engine != EngineKind::Claude
        || update["sessionUpdate"] != "agent_message_chunk"
        || meta["kind"] != "mcpServerStatus"
    {
        return Some(params);
    }
    let server = meta["server"].as_str().filter(|server| {
        !server.is_empty()
            && server.len() <= 128
            && server
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    })?;
    let notice = meta["status"].as_str()?;
    let title = match (language, notice) {
        ("ru", "failed") => format!("Не удалось запустить сервер MCP «{server}»"),
        ("ru", "needs-auth") => format!("Сервер MCP «{server}» требует входа"),
        (_, "failed") => format!("MCP server {server} failed to start"),
        (_, "needs-auth") => format!("MCP server {server} requires sign-in"),
        _ => return None,
    };
    Some(json!({"sessionId":params["sessionId"],"update":{
        "sessionUpdate":"tool_call","toolCallId":format!("mcp-server-status:{server}"),
        "title":title,"kind":"other","status":"failed",
        "_meta":{"cortexMcpServerStatus":{"server":server,"status":notice}}
    }}))
}

pub(crate) mod degenerate {
    use serde_json::Value;
    use std::collections::HashSet;
    use std::hash::{Hash, Hasher};

    /// Text only the runtime's own prompt carries (the recovery capsule header, the
    /// host's reminder wrapper, the runtime status line). An agent message quoting
    /// it is the model replaying its prompt as its reply.
    pub(crate) const ECHO_MARKERS: &[&str] = &[
        "Cortex retained-state recovery capsule",
        "<system-reminder>",
        "Runtime status:",
    ];
    /// A marker starting within this many characters of the message start is an echo
    /// (the observed replays began with a few stray characters before the header).
    pub(crate) const ECHO_OPENING: usize = 80;
    /// The repetition rule applies once a message has this many characters.
    pub(crate) const REPETITION_FLOOR: usize = 1_000;
    /// Share of sampled 16-character shingles already seen earlier in the message.
    pub(crate) const REPETITION_SHARE: f64 = 0.30;
    const SHINGLE: usize = 16;
    const STRIDE: usize = 4;
    /// One agent message with no tool call between its parts.
    pub(crate) const LENGTH_CEILING: usize = 16_000;

    #[derive(Debug, Clone, PartialEq)]
    pub(crate) struct Trip {
        pub rule: &'static str,
        pub message_id: Option<String>,
        pub chars: usize,
        pub repeated_share: Option<f64>,
        /// The tool a `tool_loop` or `tool_calls` trip is about, or the seconds of a
        /// `silence` trip in `count`.
        pub tool: Option<String>,
        pub count: Option<usize>,
    }
    impl Trip {
        pub(crate) fn refusal() -> Self {
            Trip {
                rule: "refusal",
                message_id: None,
                chars: 0,
                repeated_share: None,
                tool: None,
                count: None,
            }
        }
    }

    /// An agent text chunk (message or thought) of an ACP `session/update`.
    pub(crate) fn agent_text(update: &Value) -> bool {
        matches!(
            update["sessionUpdate"].as_str(),
            Some("agent_message_chunk" | "agent_thought_chunk")
        )
    }

    /// The current agent message of one turn. A message is the run of
    /// `agent_message_chunk` updates with one `messageId` (or, without ids, the run
    /// between tool calls); a tool call ends it.
    #[derive(Default)]
    pub(crate) struct Watch {
        id: Option<String>,
        chars: Vec<char>,
        seen: HashSet<u64>,
        sampled: usize,
        repeated: usize,
        /// Character positions where an echo marker starts in this message.
        echoes: std::collections::BTreeSet<usize>,
    }
    impl Watch {
        pub(crate) fn observe(&mut self, update: &Value) -> Option<Trip> {
            match update["sessionUpdate"].as_str() {
                Some("agent_message_chunk") => {}
                Some("tool_call" | "tool_call_update") => {
                    self.start(None);
                    return None;
                }
                _ => return None,
            }
            let text = update["content"]["text"].as_str()?;
            let id = update["messageId"].as_str().map(str::to_owned);
            if id.is_some() && id != self.id {
                self.start(id);
            }
            self.push(text)
        }
        fn start(&mut self, id: Option<String>) {
            *self = Watch {
                id,
                ..Watch::default()
            };
        }
        fn share(&self) -> f64 {
            if self.sampled == 0 {
                0.0
            } else {
                self.repeated as f64 / self.sampled as f64
            }
        }
        fn trip(&self, rule: &'static str) -> Trip {
            Trip {
                rule,
                message_id: self.id.clone(),
                chars: self.chars.len(),
                repeated_share: (rule == "repetition")
                    .then(|| (self.share() * 1000.0).round() / 1000.0),
                tool: None,
                count: None,
            }
        }
        pub(crate) fn push(&mut self, text: &str) -> Option<Trip> {
            let start = self.chars.len();
            self.chars.extend(text.chars());
            // Only the new text, and the tail a marker could straddle, is searched.
            let longest = ECHO_MARKERS
                .iter()
                .map(|m| m.chars().count())
                .max()
                .unwrap_or(1);
            let from = start.saturating_sub(longest - 1);
            let window: String = self.chars[from..].iter().collect();
            for marker in ECHO_MARKERS {
                for (byte, _) in window.match_indices(marker) {
                    self.echoes.insert(from + window[..byte].chars().count());
                }
            }
            // A replayed prompt opens the message with a marker (after a few stray
            // characters) or repeats markers; a reply that quotes one once inside its
            // own prose (likely when the project is this runtime's own source) is not.
            if self.echoes.iter().any(|&at| at < ECHO_OPENING) || self.echoes.len() >= 2 {
                return Some(self.trip("echo"));
            }
            while self.sampled * STRIDE + SHINGLE <= self.chars.len() {
                let at = self.sampled * STRIDE;
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                self.chars[at..at + SHINGLE].hash(&mut hasher);
                if !self.seen.insert(hasher.finish()) {
                    self.repeated += 1;
                }
                self.sampled += 1;
            }
            if self.chars.len() >= REPETITION_FLOOR && self.share() >= REPETITION_SHARE {
                return Some(self.trip("repetition"));
            }
            if self.chars.len() >= LENGTH_CEILING {
                return Some(self.trip("length"));
            }
            None
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use serde_json::json;

        fn chunk(id: &str, text: &str) -> Value {
            json!({"sessionUpdate":"agent_message_chunk","messageId":id,"content":{"type":"text","text":text}})
        }
        /// Streams `text` in engine-sized chunks and returns the first trip.
        fn stream(watch: &mut Watch, id: &str, text: &str) -> Option<Trip> {
            let chars: Vec<char> = text.chars().collect();
            chars
                .chunks(23)
                .find_map(|c| watch.observe(&chunk(id, &c.iter().collect::<String>())))
        }
        /// Ordinary prose that never repeats a 16-character window.
        fn prose(chars: usize) -> String {
            const WORDS: &[&str] = &[
                "the", "runtime", "review", "found", "that", "worker", "report", "module",
                "change", "test", "passes", "after", "fixing", "schema", "session", "record",
                "event", "plan", "budget", "owner", "answer", "question", "file", "path", "scope",
                "result", "check", "command", "output", "capsule", "context", "engine", "model",
                "route", "store", "commit", "branch", "diff", "line", "error", "warning", "build",
                "cargo", "crate", "function", "value", "field", "type", "trait", "async", "await",
                "lock", "queue", "stream", "chunk", "message", "turn", "cancel", "grace", "retry",
            ];
            let mut out = String::new();
            let mut n: u64 = 7;
            while out.chars().count() < chars {
                n = n
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                out.push_str(WORDS[(n >> 33) as usize % WORDS.len()]);
                out.push_str(if n % 11 == 0 { ". " } else { " " });
            }
            out
        }

        #[test]
        fn an_echoed_capsule_reminder_or_status_line_trips_echo() {
            for text in [
                "Understood. Cortex retained-state recovery capsule. The following JSON is recorded data",
                "Done.\n<system-reminder>\nThe user's settings changed.\n</system-reminder>",
                "Plan accepted.\n\nRuntime status: PLANNING, revision 3",
            ] {
                let mut watch = Watch::default();
                let trip = stream(&mut watch, "m1", text).expect(text);
                assert_eq!(trip.rule, "echo");
                assert_eq!(trip.message_id.as_deref(), Some("m1"));
            }
            // A marker split across two chunks is still found.
            let mut watch = Watch::default();
            assert!(watch.observe(&chunk("m", "ok <system-")).is_none());
            assert_eq!(
                watch.observe(&chunk("m", "reminder> x")).unwrap().rule,
                "echo"
            );
        }
        #[test]
        fn a_marker_quoted_once_inside_prose_is_not_an_echo_but_a_repeated_one_is() {
            // A worker explaining this runtime's own source may quote a marker once.
            let quoted = format!(
                "{} The engine wraps hook output in a <system-reminder> tag, so the parser skips it. {}",
                prose(400),
                prose(200)
            );
            let mut watch = Watch::default();
            assert_eq!(stream(&mut watch, "m", &quoted), None);
            // The same marker repeated in one message is a replayed prompt.
            let repeated = format!("{quoted} Then another <system-reminder> block followed.");
            let mut watch = Watch::default();
            assert_eq!(stream(&mut watch, "m", &repeated).unwrap().rule, "echo");
            // The observed capsule replay opened with stray characters before the header.
            let mut watch = Watch::default();
            let replay = "oftware CoreDump\n\nCopyrightCopyright © Kagi\n\nCortex retained-state recovery capsule. {\"access_mode\":\"auto\"}";
            assert_eq!(stream(&mut watch, "m", replay).unwrap().rule, "echo");
        }
        #[test]
        fn a_looping_message_trips_repetition_but_ordinary_text_does_not() {
            // The observed loop: one handle repeated without end.
            let mut watch = Watch::default();
            let trip = stream(&mut watch, "m", &"guner@guner@".repeat(400)).unwrap();
            assert_eq!(trip.rule, "repetition");
            assert!(
                trip.chars >= REPETITION_FLOOR && trip.chars < 1_100,
                "{trip:?}"
            );
            assert!(trip.repeated_share.unwrap() >= REPETITION_SHARE);
            // A paragraph pasted again and again, as a stuck model repeats itself.
            let mut watch = Watch::default();
            let paragraph = prose(300);
            assert_eq!(
                stream(&mut watch, "m", &paragraph.repeat(12)).unwrap().rule,
                "repetition"
            );
            // A long ordinary message, with a little repeated markup, stays clear.
            let mut watch = Watch::default();
            let ordinary = format!(
                "{}\n| a | b |\n| --- | --- |\n| 1 | 2 |\n{}",
                prose(6_000),
                prose(6_000)
            );
            assert_eq!(stream(&mut watch, "m", &ordinary), None);
            assert!(watch.share() < 0.1, "{}", watch.share());
            // Under the floor even a short repeated phrase is left alone.
            let mut watch = Watch::default();
            assert_eq!(stream(&mut watch, "m", &"ok ".repeat(300)), None);
        }
        #[test]
        fn one_long_message_without_a_tool_call_trips_length() {
            let mut watch = Watch::default();
            // The 13,121-character consultant message is legitimate.
            assert_eq!(stream(&mut watch, "c", &prose(13_121)), None);
            let mut watch = Watch::default();
            let trip = stream(&mut watch, "m", &prose(20_000)).unwrap();
            assert_eq!(trip.rule, "length");
            assert!((LENGTH_CEILING..LENGTH_CEILING + 23).contains(&trip.chars));
            // A tool call between the parts ends the message: no single message is long.
            let mut watch = Watch::default();
            for _ in 0..3 {
                assert_eq!(stream(&mut watch, "m", &prose(9_000)), None);
                assert!(watch
                    .observe(&json!({"sessionUpdate":"tool_call","toolCallId":"t","status":"in_progress"}))
                    .is_none());
            }
            // So does a new message id.
            let mut watch = Watch::default();
            assert_eq!(stream(&mut watch, "a", &prose(9_000)), None);
            assert_eq!(stream(&mut watch, "b", &prose(9_000)), None);
        }
        #[test]
        fn only_agent_message_text_is_watched() {
            let mut watch = Watch::default();
            let thought = json!({"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"<system-reminder>"}});
            assert!(watch.observe(&thought).is_none());
            let tool =
                json!({"sessionUpdate":"tool_call","toolCallId":"t","title":"Runtime status:"});
            assert!(watch.observe(&tool).is_none());
            assert!(agent_text(&thought));
            assert!(!agent_text(&tool));
        }
    }
}

/// Signal every currently registered command on this exact worker channel,
/// then give their owning monitors a shared bounded window to retain outcomes.
async fn stop_channel_commands(commands: &crate::native_commands::Running, channel: &str) {
    let waits = {
        let commands = commands.lock().await;
        commands
            .values()
            .filter(|command| command.channel == channel)
            .map(|command| {
                request_command_stop(command);
                command.done.clone()
            })
            .collect::<Vec<_>>()
    };
    let _ = tokio::time::timeout(Duration::from_secs(6), async {
        for mut done in waits {
            let _ = done.wait_for(|done| *done).await;
        }
    })
    .await;
}

/// The runtime's stop of a running command. Its receipt records `runtime_stopped`, never
/// `owner_stopped`; a stop already requested (by the owner) keeps its own origin.
pub(super) fn request_command_stop(command: &crate::native_owner_controls::RunningCommand) {
    crate::native_owner_controls::request_stop(
        &command.cancel,
        &command.origin,
        crate::native_command_supervisor::StopReason::RuntimeStopped,
    );
}

async fn stop_uncited(commands: &crate::native_commands::Running, channel: &str, cited: &[String]) {
    let waits = {
        let commands = commands.lock().await;
        commands
            .iter()
            .filter(|(reference, command)| command.channel == channel && !cited.contains(reference))
            .map(|(_, command)| {
                request_command_stop(command);
                command.done.clone()
            })
            .collect::<Vec<_>>()
    };
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        for mut done in waits {
            let _ = done.wait_for(|done| *done).await;
        }
    })
    .await;
}

#[cfg(test)]
mod supersede_tests {
    use super::*;
    use crate::native_owner_controls::RunningCommand;
    use tokio::sync::watch;

    fn running(task: &str) -> (RunningCommand, watch::Receiver<bool>, watch::Sender<bool>) {
        let (cancel, observed) = watch::channel(false);
        let (done_tx, done) = watch::channel(false);
        (
            RunningCommand {
                task: task.into(),
                channel: task.into(),
                cancel,
                done,
                origin: Default::default(),
            },
            observed,
            done_tx,
        )
    }

    #[test]
    fn a_runtime_stop_never_records_the_owner_as_its_origin() {
        use crate::native_command_supervisor::StopReason;
        use crate::native_owner_controls::{request_stop, requested_stop};
        let (runtime_stop, stopped, _) = running("t");
        request_command_stop(&runtime_stop);
        request_stop(
            &runtime_stop.cancel,
            &runtime_stop.origin,
            StopReason::OwnerStopped,
        );
        assert!(*stopped.borrow());
        assert_eq!(
            requested_stop(&runtime_stop.origin),
            StopReason::RuntimeStopped
        );

        let (owner_stop, stopped, _) = running("t");
        request_stop(
            &owner_stop.cancel,
            &owner_stop.origin,
            StopReason::OwnerStopped,
        );
        // A later runtime stop of the same command does not rewrite the owner's.
        request_command_stop(&owner_stop);
        assert!(*stopped.borrow());
        assert_eq!(requested_stop(&owner_stop.origin), StopReason::OwnerStopped);

        let (unrequested, _, _) = running("t");
        unrequested.cancel.send_replace(true);
        request_command_stop(&unrequested);
        assert_eq!(
            requested_stop(&unrequested.origin),
            StopReason::StopOriginUnknown
        );
    }

    #[tokio::test]
    async fn result_submit_stops_only_uncited_own_commands_and_waits_for_them() {
        let map: crate::native_commands::Running = Default::default();
        let (cited, cited_cancel, _c) = running("t");
        let (stray, mut stray_cancel, stray_done) = running("t");
        let mut watcher = stray_cancel.clone();
        let (foreign, foreign_cancel, _f) = running("other");
        {
            let mut m = map.lock().await;
            m.insert("native-command:cited".into(), cited);
            m.insert("native-command:stray".into(), stray);
            m.insert("native-command:foreign".into(), foreign);
        }
        // The command's monitor reports done once it sees the stop.
        tokio::spawn(async move {
            watcher.changed().await.unwrap();
            stray_done.send_replace(true);
        });
        stop_uncited(&map, "t", &["native-command:cited".to_owned()]).await;
        assert!(*stray_cancel.borrow_and_update(), "uncited command stopped");
        assert!(!*cited_cancel.borrow(), "cited command left running");
        assert!(!*foreign_cancel.borrow(), "another task untouched");
        assert!(
            *map.lock().await["native-command:stray"].done.borrow(),
            "waited for settlement"
        );
        stop_uncited(&map, "t", &["native-command:cited".to_owned()]).await;
        assert!(
            !stray_cancel.has_changed().unwrap(),
            "stop signal issued once"
        );
    }
}

/// How long a launch refused for a missing or unusable engine file keeps retrying.
const LAUNCH_RETRY_WINDOW: Duration = Duration::from_secs(60);

/// How long a start whose scope the user manager refused as masked keeps retrying when
/// the hold itself is not observable here (only the engine's stderr names the mask). An
/// observed hold (`service_hold::held`) is waited out without this bound.
const MASKED_SCOPE_RETRY_WINDOW: Duration = Duration::from_secs(10 * 60);

/// One maintenance wait of a start under the package upgrade hold
/// (`NATIVE_RESOURCE_WAITING` with reason `service_upgrade_hold`). It spans the refused
/// attempts of that start and ends (`NATIVE_RESOURCE_WAIT_ENDED`) when dropped: once an
/// attempt is no longer refused, or the start ends.
struct HoldNotice {
    executor: Arc<StoreExecutor>,
    task: String,
    id: String,
}
impl Drop for HoldNotice {
    fn drop(&mut self) {
        // Queued on the owned writer, also when the start is dropped mid-wait.
        let (task, id) = (self.task.clone(), self.id.clone());
        let _ = self.executor.write(move |db| {
            lifecycle::event_tx(
                db,
                &task,
                "NATIVE_RESOURCE_WAIT_ENDED",
                json!({"wait_id":id}),
            )?;
            Ok(())
        });
    }
}

/// Waits while the package upgrade holds this service's unit (`service_hold::held`), and
/// until `retry_at` after a scope refused as masked. This is maintenance, not a failed
/// start: it opens one `notice` for the start and consumes no start attempt, retry,
/// recovery or engine fallback. A stop of the service, the batch or the worker ends it
/// (the next service recovers the work); the start deadline does not, and the caller
/// moves the deadline by the time waited, which this returns.
async fn wait_out_service_hold(
    executor: &Arc<StoreExecutor>,
    task: &str,
    assignment: Option<&str>,
    epoch: i64,
    interrupts: [Option<&LaunchInterrupts>; 2],
    retry_at: Option<tokio::time::Instant>,
    notice: &mut Option<HoldNotice>,
) -> CoreResult<Duration> {
    let began = tokio::time::Instant::now();
    loop {
        let now = tokio::time::Instant::now();
        let held = crate::service_hold::held();
        if !held && retry_at.is_none_or(|at| now >= at) {
            break;
        }
        if let Some(stop) = interrupts.iter().flatten().find_map(|i| i.stopped()) {
            return Err(stop);
        }
        if notice.is_none() {
            let id = crate::native_effects::identity()?;
            let (t, a, wait_id) = (task.to_owned(), assignment.map(str::to_owned), id.clone());
            receive(executor.write(move |db| {
                let (_, revision) = lifecycle::domain::task_tx(db, &t)?;
                lifecycle::event_tx(
                    db,
                    &t,
                    "NATIVE_RESOURCE_WAITING",
                    json!({"wait_id":wait_id,"assignment_ref":a,"owner_epoch":epoch,
                        "revision":revision,"reason":crate::service_hold::REASON,
                        "observed":if held {"unit_masked"} else {"scope_refused_masked"}}),
                )?;
                Ok(())
            })?)
            .await?;
            *notice = Some(HoldNotice {
                executor: executor.clone(),
                task: task.to_owned(),
                id,
            });
        }
        let pause = match retry_at {
            Some(at) if !held && at > now => (at - now).min(Duration::from_secs(1)),
            _ => Duration::from_secs(1),
        };
        tokio::time::sleep(pause).await;
    }
    Ok(began.elapsed())
}

/// A launch refusal caused by an engine executable or the Codex launcher being absent or
/// unusable, which a finished package upgrade repairs without any change here.
fn transient_launch_refusal(error: &Error) -> bool {
    matches!(error, Error::InvalidField { field, reason }
        if matches!(field.as_str(), "executable" | "codex_launcher")
            && matches!(*reason, "missing_or_wrong_type" | "prepared_file_unusable" | "codex_launcher_unavailable"))
}

#[cfg(test)]
mod batch_scheduling_tests {
    use super::*;

    #[test]
    fn read_batch_group_keeps_shared_receipts_and_writer_members_ordered() {
        let file = |path| json!({"tool":"project_read","arguments":{"path":path}});
        let report = |id| json!({"tool":"read_report","arguments":{"report_id":id}});
        let list = json!({"tool":"list_reports","arguments":{}});
        let git = json!({"tool":"project_git","arguments":{"kind":"status","request_key":"git"}});
        assert_eq!(
            CorePolicy::batch_group(&[file("a"), file("b"), file("c"), file("d")]),
            3
        );
        assert_eq!(
            CorePolicy::batch_group(&[file("a"), list.clone(), report("r")]),
            3
        );
        assert_eq!(
            CorePolicy::batch_group(&[file("a"), file("a"), file("b")]),
            1
        );
        assert_eq!(CorePolicy::batch_group(&[report("r"), report("r")]), 1);
        assert_eq!(
            CorePolicy::batch_group(&[report("r"), git.clone(), list.clone()]),
            1
        );
        assert_eq!(CorePolicy::batch_group(&[git, list]), 1);
    }
}

#[cfg(test)]
mod independent_batch_tests {
    use super::independent_read_at;
    use serde_json::json;
    use std::path::Path;

    #[test]
    fn a_batch_is_independent_only_when_every_member_is_an_unprotected_read() {
        let root = Path::new("/nonexistent-project-root");
        let batch = |calls: serde_json::Value| json!({"calls":calls});
        let read = |path: &str| json!({"tool":"project_read","arguments":{"path":path}});
        assert!(independent_read_at(
            root,
            "read_batch",
            &batch(json!([read("src/lib.rs"), read("docs/a.md")]))
        ));
        // A protected, absolute or unsafe path, a non-read member, an empty
        // batch or a nested batch keeps the whole batch an ordered barrier.
        for calls in [
            json!([read("src/lib.rs"), read(".cortex/state")]),
            json!([read("/etc/hosts")]),
            json!([read("../outside")]),
            json!([read("src/lib.rs"), {"tool":"command_status","arguments":{}}]),
            json!([read("src/lib.rs"), {"tool":"project_git","arguments":{"kind":"status","request_key":"g"}}]),
            json!([read("src/lib.rs"), {"tool":"project_edit","arguments":{}}]),
            json!([{"tool":"read_batch","arguments":{"calls":[]}}]),
            json!([]),
        ] {
            assert!(
                !independent_read_at(root, "read_batch", &batch(calls.clone())),
                "{calls}"
            );
        }
        assert!(!independent_read_at(
            root,
            "project_edit",
            &json!({"path":"a"})
        ));
    }

    #[test]
    fn a_batch_of_session_data_reads_is_independent() {
        let root = Path::new("/nonexistent-project-root");
        let read = |path: &str| json!({"tool":"project_read","arguments":{"path":path}});
        for tool in ["read_large_output", "read_capsule"] {
            assert!(independent_read_at(root, tool, &json!({})), "{tool}");
        }
        let calls = json!([read("src/lib.rs"),
            {"tool":"read_large_output","arguments":{"large_output_id":"lo_1"}},
            {"tool":"read_capsule","arguments":{}}]);
        assert!(independent_read_at(
            root,
            "read_batch",
            &json!({"calls":calls})
        ));
        for tool in ["command_status", "project_git"] {
            assert!(!independent_read_at(root, tool, &json!({})), "{tool}");
        }
    }

    #[test]
    fn the_brief_prompt_leads_with_context_and_digest_in_a_fixed_order() {
        let brief = json!({"acceptance":{"a":1},"zeta":2,"stage":"execution",
            "predecessor_digest":[{"node":"scan"}],"coordinator_context":{"facts":["f"]}});
        let text = super::ordered_prompt(&brief);
        assert!(text.starts_with("{\"coordinator_context\":"));
        assert!(
            text.find("coordinator_context").unwrap() < text.find("predecessor_digest").unwrap()
        );
        assert!(text.find("predecessor_digest").unwrap() < text.find("acceptance").unwrap());
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&text).unwrap(),
            brief
        );
        let plain = json!({"b":1});
        assert_eq!(super::ordered_prompt(&plain), plain.to_string());
    }
}
