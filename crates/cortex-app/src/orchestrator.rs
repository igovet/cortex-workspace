//! Per-task driver: coordinator turns, worker scheduling, review, verification, reconciliation.
//! It never decides domain rules: every transition goes through aggregate methods; tools (MCP) mutate
//! the store from the engine side and the driver observes the result by re-reading it after each turn.
use crate::brief::{build_brief, render_prompt, BriefInput, Predecessor};
use crate::composer::{compose, coordinator_language_directive, Engine, WORKER_LANGUAGE_DIRECTIVE};
use crate::error::{AppError, AppResult};
use crate::notify::Notifier;
use crate::runtime::*;
use crate::services::{worker_session_id, SettingsService, TaskService, COORDINATOR_SESSION};
use crate::store::Store;
use cortex_domain::*;
use cortex_store::Resources;
use serde_json::{json, Value};

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinSet;

/// Environment of the `cortex` MCP server entry for one channel. Same contract as `cortex_tools::mcp_env`.
pub type McpEnvFn = fn(&Path, &TaskRef, &ChannelId, &str) -> Vec<(String, String)>;

pub fn default_mcp_env(home: &Path, task: &TaskRef, channel: &ChannelId, secret: &str) -> Vec<(String, String)> {
    vec![
        ("CORTEX_HOME".into(), home.to_string_lossy().into_owned()),
        ("CORTEX_PROJECT_ID".into(), task.project.to_string()),
        ("CORTEX_TASK_ID".into(), task.task.to_string()),
        ("CORTEX_CHANNEL_ID".into(), channel.to_string()),
        ("CORTEX_CHANNEL_SECRET".into(), secret.to_string()),
    ]
}

#[derive(Clone)]
pub struct OrchestratorConfig {
    /// Data home handed to the MCP process (`CORTEX_HOME`).
    pub home: PathBuf,
    pub max_nudges: u32,
    /// Poll interval while waiting for tools/owner (the MCP process mutates the store out of process).
    pub poll: Duration,
    pub verification_timeout: Duration,
    pub mcp_env: McpEnvFn,
}

impl OrchestratorConfig {
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self {
            home: home.into(),
            max_nudges: 1,
            poll: Duration::from_millis(250),
            verification_timeout: Duration::from_secs(600),
            mcp_env: default_mcp_env,
        }
    }
}

/// Cancellation shared between `App::stop_task` and the driver.
#[derive(Clone)]
pub struct CancelToken(Arc<watch::Sender<bool>>);

impl CancelToken {
    pub fn new() -> Self {
        Self(Arc::new(watch::channel(false).0))
    }
    pub fn cancel(&self) {
        self.0.send_replace(true);
    }
    pub fn is_cancelled(&self) -> bool {
        *self.0.borrow()
    }
    async fn cancelled(&self) {
        let mut rx = self.0.subscribe();
        let _ = rx.wait_for(|c| *c).await;
    }
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

struct Live {
    session: Arc<dyn AgentSession>,
    transcript: String,
    channel: ChannelId,
}

pub struct Orchestrator {
    store: Arc<dyn Store>,
    runtime: Arc<dyn AgentRuntime>,
    resources: Arc<Resources>,
    notifier: Arc<Notifier>,
    cfg: OrchestratorConfig,
    at: TaskRef,
    cancel: CancelToken,
    tasks: TaskService,
    settings: SettingsService,
    coordinator: tokio::sync::Mutex<Option<Arc<Live>>>,
    /// Open sessions, so a stop can cancel running turns.
    live: Mutex<Vec<Arc<Live>>>,
}

fn secret() -> String {
    format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple())
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

impl Orchestrator {
    pub fn new(
        store: Arc<dyn Store>,
        runtime: Arc<dyn AgentRuntime>,
        resources: Arc<Resources>,
        notifier: Arc<Notifier>,
        cfg: OrchestratorConfig,
        at: TaskRef,
        cancel: CancelToken,
    ) -> Arc<Self> {
        Arc::new(Self {
            tasks: TaskService::new(store.clone()),
            settings: SettingsService::new(store.clone()),
            store,
            runtime,
            resources,
            notifier,
            cfg,
            at,
            cancel,
            coordinator: tokio::sync::Mutex::new(None),
            live: Mutex::new(vec![]),
        })
    }

    // ------------------------------------------------------------ helpers

    fn task(&self) -> AppResult<Task> {
        self.tasks.get(&self.at)
    }
    fn tx(&self, f: &mut dyn FnMut(&mut Task) -> Result<DomainEvent, DomainError>) -> AppResult<Task> {
        let t = self.tasks.transition(&self.at, f)?;
        self.notifier.notify();
        Ok(t)
    }
    fn note(&self, text: impl Into<String>) {
        let _ = EventLog::append(&*self.store, &self.at, &DomainEvent::note(text));
    }
    fn nodes(&self) -> AppResult<Vec<Node>> {
        Ok(NodeRepo::list(&*self.store, &self.at)?)
    }
    fn node_tx(&self, id: &NodeId, f: &mut dyn FnMut(&mut Node) -> Result<DomainEvent, DomainError>) -> AppResult<Node> {
        let mut ev = None;
        let n = NodeRepo::update(&*self.store, &self.at, id, &mut |n| {
            ev = Some(f(n)?);
            Ok(())
        })?;
        if let Some(e) = ev {
            EventLog::append(&*self.store, &self.at, &e)?;
        }
        self.notifier.notify();
        Ok(n)
    }
    fn fail_task(&self, reason: &str) {
        let _ = self.tx(&mut |t| t.fail(reason));
    }
    fn record(&self, live: &Live, mut entry: Value) {
        entry["at"] = json!(now());
        let _ = TranscriptLog::append(&*self.store, &self.at, &live.transcript, &entry);
        self.notifier.notify();
    }

    async fn sleep_or_cancel(&self, d: Duration) {
        tokio::select! { _ = tokio::time::sleep(d) => {}, _ = self.cancel.cancelled() => {} }
    }

    // ------------------------------------------------------------ sessions

    #[allow(clippy::too_many_arguments)]
    async fn open(
        &self,
        route: Route,
        role: SessionRole,
        profile: &str,
        stage: &str,
        node: Option<&NodeId>,
        competencies: &[String],
        transcript: String,
    ) -> AppResult<Arc<Live>> {
        let engine = Engine::from_name(route.engine()).ok_or_else(|| AppError::Runtime(format!("unsupported engine `{}`", route.engine())))?;
        let system_prompt = compose(&self.resources, profile, stage, engine, competencies, &self.settings.language()?)
            .map_err(|e| AppError::Runtime(e.to_string()))?;
        let channel = match (role, node) {
            (SessionRole::Coordinator, _) => Channel::coordinator(),
            (SessionRole::Worker, Some(n)) => Channel::worker(profile, stage, n.clone())?,
            (SessionRole::Worker, None) => return Err(AppError::Invalid("worker session needs a node".into())),
        };
        let secret = secret();
        ChannelRepo::create(&*self.store, &self.at, &channel, &secret)?;
        let project = ProjectRepo::get(&*self.store, &self.at.project)?.ok_or_else(|| AppError::NotFound("project".into()))?;
        let req = SessionRequest {
            session_id: format!("{}-{}", self.at.task, transcript),
            route: route.clone(),
            role,
            profile: profile.into(),
            stage: stage.into(),
            system_prompt,
            mcp_env: (self.cfg.mcp_env)(&self.cfg.home, &self.at, channel.id(), &secret),
            cwd: project.root().to_path_buf(),
        };
        let opened = tokio::select! {
            r = self.runtime.open_session(req) => r,
            _ = self.cancel.cancelled() => Err(RuntimeError("cancelled".into())),
        };
        let session = match opened {
            Ok(s) => s,
            Err(e) => {
                let _ = ChannelRepo::revoke(&*self.store, &self.at, channel.id());
                return Err(AppError::Runtime(e.to_string()));
            }
        };
        let live = Arc::new(Live { session: Arc::from(session), transcript, channel: channel.id().clone() });
        self.record(
            &live,
            json!({"kind":"session_open","role": if role == SessionRole::Coordinator {"coordinator"} else {"worker"},
                "node": node.map(|n| n.to_string()), "profile": profile, "stage": stage, "route": route.to_string()}),
        );
        self.live.lock().unwrap().push(live.clone());
        Ok(live)
    }

    async fn end(&self, live: &Arc<Live>) {
        live.session.close().await;
        let _ = ChannelRepo::revoke(&*self.store, &self.at, &live.channel);
        self.live.lock().unwrap().retain(|l| !Arc::ptr_eq(l, live));
    }

    /// One turn; records the prompt, every update and the turn end.
    async fn turn(&self, live: &Live, text: &str) -> Result<StopReason, String> {
        self.record(live, json!({"kind":"prompt","text":text}));
        let mut sink = |v: Value| self.record(live, json!({"kind":"update","update":v}));
        let fut = live.session.prompt(text, &mut sink);
        tokio::pin!(fut);
        let res = tokio::select! {
            r = &mut fut => r,
            _ = self.cancel.cancelled() => {
                live.session.cancel().await;
                match tokio::time::timeout(Duration::from_secs(5), &mut fut).await {
                    Ok(r) => r,
                    Err(_) => Err(RuntimeError("cancelled".into())),
                }
            }
        };
        match &res {
            Ok(s) => self.record(live, json!({"kind":"turn_end","stop":format!("{s:?}")})),
            Err(e) => self.record(live, json!({"kind":"turn_end","error":e.0})),
        }
        res.map_err(|e| e.0)
    }

    async fn coordinator_live(&self) -> AppResult<Arc<Live>> {
        let mut slot = self.coordinator.lock().await;
        if let Some(l) = slot.as_ref() {
            return Ok(l.clone());
        }
        let route = self.settings.coordinator_route()?;
        let live = self.open(route, SessionRole::Coordinator, "orchestrator", "planning", None, &[], COORDINATOR_SESSION.into()).await?;
        *slot = Some(live.clone());
        Ok(live)
    }

    async fn coordinator_turn(&self, text: &str) -> AppResult<()> {
        let live = self.coordinator_live().await?;
        if let Err(e) = self.turn(&live, text).await {
            self.note(format!("coordinator turn failed: {e}"));
            // A broken session is not reused.
            if !self.cancel.is_cancelled() {
                self.end(&live).await;
                *self.coordinator.lock().await = None;
            }
        }
        Ok(())
    }

    fn language_directive(&self) -> String {
        coordinator_language_directive(&self.settings.language().unwrap_or_else(|_| "en".into()))
    }

    // ------------------------------------------------------------ main loop

    pub async fn run(self: Arc<Self>) {
        if let Err(e) = self.run_inner().await {
            if !self.cancel.is_cancelled() {
                self.fail_task(&e.to_string());
            }
        }
        self.cleanup().await;
        self.notifier.notify();
    }

    async fn run_inner(self: &Arc<Self>) -> AppResult<()> {
        loop {
            if self.cancel.is_cancelled() {
                return Ok(());
            }
            let task = self.task()?;
            match task.state() {
                TaskState::Draft => {
                    self.tx(&mut |t| t.start_planning())?;
                }
                TaskState::Planning => self.planning(&task).await?,
                TaskState::Executing => self.executing(&task).await?,
                TaskState::Reviewing => self.reviewing(&task).await?,
                TaskState::Verifying => self.verifying(&task).await?,
                TaskState::Reconciling => self.reconciling(&task).await?,
                TaskState::WaitingUser | TaskState::Paused => self.sleep_or_cancel(self.cfg.poll).await,
                TaskState::Completed | TaskState::Failed | TaskState::Cancelled => return Ok(()),
            }
        }
    }

    async fn cleanup(&self) {
        let lives: Vec<Arc<Live>> = self.live.lock().unwrap().clone();
        for l in lives {
            self.end(&l).await;
        }
        *self.coordinator.lock().await = None;
        // Nodes still running belong to sessions that no longer exist.
        if self.task().map(|t| t.state() == TaskState::Cancelled).unwrap_or(false) {
            for n in self.nodes().unwrap_or_default() {
                if n.status() == NodeStatus::Running {
                    let _ = self.node_tx(n.id(), &mut |n| n.fail("task cancelled"));
                }
            }
        }
    }

    // ------------------------------------------------------------ planning

    fn inbox_text(&self) -> String {
        let msgs = EventLog::take_inbox(&*self.store, &self.at).unwrap_or_default();
        if msgs.is_empty() {
            return String::new();
        }
        let lines: Vec<String> = msgs.iter().map(|m| format!("- [{}] {}", m.from, m.text)).collect();
        format!("\n\nMessages from the owner since your last turn:\n{}", lines.join("\n"))
    }

    fn failure_context(&self) -> String {
        let failed: Vec<String> = self
            .nodes()
            .unwrap_or_default()
            .iter()
            .filter(|n| n.status() == NodeStatus::Failed)
            .map(|n| format!("- {} ({}): {}", n.plan().id(), n.plan().objective(), n.error().unwrap_or("failed")))
            .collect();
        if failed.is_empty() {
            String::new()
        } else {
            format!("\n\nThe previous plan had failed assignments:\n{}\nCompleted assignments keep their results; revise the plan accordingly.", failed.join("\n"))
        }
    }

    async fn planning(&self, task: &Task) -> AppResult<()> {
        if task.replans() > MAX_REPLANS {
            self.fail_task("replan limit exceeded");
            return Ok(());
        }
        let prompt = format!(
            "Task goal (revision {}):\n{}{}{}\n\nStage: planning. Plan the work with `plan_submit` (then end the turn), answer directly with `answer_submit`, or ask the owner with `ask_question` and end the turn.\n\n{}",
            task.revision(),
            task.goal(),
            self.inbox_text(),
            self.failure_context(),
            self.language_directive()
        );
        self.coordinator_with_nudges(prompt, "planning", &|t| t.state() == TaskState::Planning, "submitting a plan, answer or question").await?;
        let t = self.task()?;
        if t.state() == TaskState::Executing {
            self.sync_nodes(&t)?;
        }
        Ok(())
    }

    /// Runs the coordinator turn and, while `stuck(task)` still holds, up to `max_nudges` nudge turns; then fails the task.
    async fn coordinator_with_nudges(&self, first: String, stage: &str, stuck: &(dyn Fn(&Task) -> bool + Sync), wanted: &str) -> AppResult<()> {
        let mut prompt = first;
        for attempt in 0..=self.cfg.max_nudges {
            self.coordinator_turn(&prompt).await?;
            if self.cancel.is_cancelled() || !stuck(&self.task()?) {
                return Ok(());
            }
            prompt = format!("Stage: {stage}. Your turn ended without {wanted}. Do it now with the Cortex tools, then end the turn.");
            if attempt == self.cfg.max_nudges {
                break;
            }
        }
        self.fail_task(&format!("coordinator ended its turn without {wanted}"));
        Ok(())
    }

    /// Makes the store hold one fresh node per plan node (completed work is kept).
    fn sync_nodes(&self, task: &Task) -> AppResult<()> {
        let Some(plan) = task.plan() else { return Ok(()) };
        let existing = self.nodes()?;
        for fresh in nodes_from_plan(plan)? {
            match existing.iter().find(|n| n.id() == fresh.id()) {
                Some(n) if n.status() != NodeStatus::Failed => {}
                _ => NodeRepo::put(&*self.store, &self.at, &fresh)?,
            }
        }
        self.notifier.notify();
        Ok(())
    }

    // ------------------------------------------------------------ executing

    /// Plan nodes plus the repair nodes of the current review cycle.
    fn active_nodes(&self, task: &Task) -> AppResult<Vec<Node>> {
        let Some(plan) = task.plan() else { return Ok(vec![]) };
        let repair = format!("n_repair_r{}_c{}", task.revision(), task.review_cycle());
        Ok(self
            .nodes()?
            .into_iter()
            .filter(|n| match n.kind() {
                NodeKind::Execution => plan.node(n.plan().id()).is_some(),
                NodeKind::Repair => n.id().as_str() == repair,
                NodeKind::Review => false,
            })
            .collect())
    }

    async fn executing(self: &Arc<Self>, task: &Task) -> AppResult<()> {
        if task.plan().is_none() {
            self.fail_task("executing without a plan");
            return Ok(());
        }
        self.sync_nodes(task)?;
        // Nodes left Running by a previous app run have no session any more.
        for n in self.active_nodes(task)? {
            if n.status() == NodeStatus::Running && !self.has_live_node(n.id()) {
                self.node_tx(n.id(), &mut |n| {
                    n.reset_for_retry()?;
                    Ok(DomainEvent::note(format!("node {} restarted after interruption", n.id())))
                })?;
            }
        }
        let mut set: JoinSet<()> = JoinSet::new();
        loop {
            if self.cancel.is_cancelled() {
                // Workers see the cancellation in their own turn, cancel the engine and close their sessions.
                while set.join_next().await.is_some() {}
                return Ok(());
            }
            let task = self.task()?;
            if !matches!(task.state(), TaskState::Executing | TaskState::WaitingUser) {
                set.abort_all();
                return Ok(());
            }
            let mut nodes = self.active_nodes(&task)?;
            for id in blocked_nodes(&nodes) {
                self.node_tx(&id, &mut |n| n.fail("a dependency failed"))?;
            }
            nodes = self.active_nodes(&task)?;
            let done = nodes.iter().all(|n| matches!(n.status(), NodeStatus::Completed | NodeStatus::Failed));
            if done && set.is_empty() {
                if task.state() != TaskState::Executing {
                    self.sleep_or_cancel(self.cfg.poll).await;
                    continue;
                }
                if nodes.is_empty() {
                    self.fail_task("plan has no executable nodes");
                } else if nodes.iter().any(|n| n.status() == NodeStatus::Failed) {
                    self.handle_failures(&task, &nodes)?;
                } else {
                    self.tx(&mut |t| t.begin_review())?;
                }
                return Ok(());
            }
            if task.state() == TaskState::Executing {
                let limit = task.plan().map(Plan::parallel_limit).unwrap_or(1);
                for id in ready_nodes(&nodes, limit) {
                    if self.start_node(&id, &task)? {
                        let this = self.clone();
                        set.spawn(async move { this.run_node(id).await });
                    }
                }
            }
            tokio::select! {
                _ = set.join_next(), if !set.is_empty() => {}
                _ = tokio::time::sleep(self.cfg.poll) => {}
                _ = self.cancel.cancelled() => {}
            }
        }
    }

    fn has_live_node(&self, id: &NodeId) -> bool {
        let prefix = format!("{id}-a");
        self.live.lock().unwrap().iter().any(|l| l.transcript.starts_with(&prefix))
    }

    fn handle_failures(&self, task: &Task, nodes: &[Node]) -> AppResult<()> {
        let failed: Vec<String> = nodes.iter().filter(|n| n.status() == NodeStatus::Failed).map(|n| n.plan().id().to_string()).collect();
        if task.can_replan() {
            self.note(format!("assignments failed ({}); asking the coordinator to replan", failed.join(", ")));
            self.tx(&mut |t| t.request_replan())?;
        } else {
            self.fail_task(&format!("assignments failed: {}", failed.join(", ")));
        }
        Ok(())
    }

    /// Resolves the route and marks the node running. `false` when the node could not start.
    fn start_node(&self, id: &NodeId, task: &Task) -> AppResult<bool> {
        let node = NodeRepo::get(&*self.store, &self.at, id)?.ok_or_else(|| AppError::NotFound(format!("node {id}")))?;
        let avoid = if node.kind() == NodeKind::Review { self.author_routes()? } else { node.tried_routes().to_vec() };
        match self.settings.node_route(node.plan(), avoid, task.goal()) {
            Ok((route, reused)) => {
                if reused {
                    self.note(format!("node {id}: no alternative route; reusing an avoided one"));
                }
                self.node_tx(id, &mut |n| n.start(route.clone()))?;
                Ok(true)
            }
            Err(e) => {
                self.node_tx(id, &mut |n| n.fail(format!("no route: {e}")))?;
                Ok(false)
            }
        }
    }

    fn author_routes(&self) -> AppResult<Vec<Route>> {
        Ok(self
            .nodes()?
            .iter()
            .filter(|n| n.kind() != NodeKind::Review && !n.plan().is_read_only() && n.status() == NodeStatus::Completed)
            .filter_map(|n| n.route().cloned())
            .collect())
    }

    fn profile_of(node: &Node) -> String {
        match (node.kind(), node.plan().role()) {
            (NodeKind::Review, _) => "worker-code-reviewer".into(),
            (_, Role::Explorer) => "worker-explorer".into(),
            (_, Role::General) => "worker-general".into(),
        }
    }

    fn report_template(&self, profile: &str) -> String {
        let suffix = profile.trim_start_matches("worker-");
        self.resources
            .profiles()
            .ok()
            .and_then(|ps| ps.into_iter().find(|p| p.name.replace('_', "-") == suffix))
            .map(|p| p.report_template)
            .unwrap_or_else(|| "general".into())
    }

    fn predecessors(&self, node: &Node, task: &Task) -> Vec<Predecessor> {
        let nodes = self.nodes().unwrap_or_default();
        let reports = ReportStore::list(&*self.store, &self.at).unwrap_or_default();
        let wanted: Vec<&Node> = match node.kind() {
            NodeKind::Execution => nodes.iter().filter(|n| node.plan().dependencies().iter().any(|d| d == n.plan().id())).collect(),
            _ => nodes.iter().filter(|n| n.status() == NodeStatus::Completed && n.kind() != NodeKind::Review && task.plan().is_some()).collect(),
        };
        wanted
            .into_iter()
            .filter_map(|n| {
                Some(Predecessor {
                    node: n.plan().id().into(),
                    role: n.plan().role().as_str().into(),
                    summary: n.result()?.summary().into(),
                    report_ids: reports.iter().filter(|r| r.node() == Some(n.id())).map(|r| r.id().to_string()).collect(),
                })
            })
            .collect()
    }

    /// Drives one node through its worker session. The outcome is left in the store (node status).
    async fn run_node(self: Arc<Self>, id: NodeId) {
        if let Err(e) = self.run_node_inner(&id).await {
            self.node_no_result(&id, format!("driver error: {e}"));
        }
    }

    async fn run_node_inner(&self, id: &NodeId) -> AppResult<()> {
        let node = NodeRepo::get(&*self.store, &self.at, id)?.ok_or_else(|| AppError::NotFound(format!("node {id}")))?;
        let task = self.task()?;
        let route = node.route().cloned().ok_or_else(|| AppError::Invalid("node has no route".into()))?;
        let profile = Self::profile_of(&node);
        let stage = if node.kind() == NodeKind::Review { "review" } else { "execution" };
        let competencies: Vec<String> = node.plan().competencies().iter().map(|c| c.as_str().to_string()).collect();
        let transcript = worker_session_id(id, node.attempts());
        let live = match self.open(route, SessionRole::Worker, &profile, stage, Some(id), &competencies, transcript).await {
            Ok(l) => l,
            Err(e) => {
                self.node_no_result(id, format!("session failed: {e}"));
                return Ok(());
            }
        };
        let brief = build_brief(&BriefInput {
            assignment_ref: id,
            node: node.plan(),
            profile: &profile,
            stage,
            goal: task.goal(),
            revision: task.revision(),
            deliverable: task.plan().and_then(|p| p.deliverable()),
            outcomes: task.plan().map(|p| p.outcomes().iter().map(|o| format!("{}: {}", o.id, o.statement.clone().unwrap_or_default())).collect()).unwrap_or_default(),
            predecessors: self.predecessors(&node, &task),
            report_template: &self.report_template(&profile),
            owner_notes: vec![],
        });
        let mut prompt = format!("{WORKER_LANGUAGE_DIRECTIVE}\n\n{}", render_prompt(&brief));
        loop {
            let res = self.turn(&live, &prompt).await;
            if self.cancel.is_cancelled() {
                break;
            }
            let cur = NodeRepo::get(&*self.store, &self.at, id)?.ok_or_else(|| AppError::NotFound(format!("node {id}")))?;
            if cur.status() != NodeStatus::Running {
                break;
            }
            if let Some(q) = QuestionRepo::list(&*self.store, &self.at)?.into_iter().find(|q| q.is_pending() && *q.from() == QuestionSource::Node(id.clone())) {
                match self.wait_answer(q.id()).await {
                    Some(answer) => {
                        prompt = format!("The owner answered your question \"{}\": {answer}\nContinue the assignment.", q.text());
                        continue;
                    }
                    None => break,
                }
            }
            let reason = match res {
                Ok(stop) => format!("turn ended ({stop:?}) without result_submit"),
                Err(e) => format!("turn failed: {e}"),
            };
            self.node_no_result(id, reason);
            break;
        }
        self.end(&live).await;
        Ok(())
    }

    async fn wait_answer(&self, qid: &QuestionId) -> Option<String> {
        loop {
            if self.cancel.is_cancelled() {
                return None;
            }
            match QuestionRepo::get(&*self.store, &self.at, qid) {
                Ok(Some(q)) if !q.is_pending() => return q.answer_text().map(String::from),
                Ok(Some(_)) => {}
                _ => return None,
            }
            if self.task().map(|t| t.state().is_terminal()).unwrap_or(true) {
                return None;
            }
            self.sleep_or_cancel(self.cfg.poll).await;
        }
    }

    /// First miss: retry on another route (back to pending). Second: the node fails.
    fn node_no_result(&self, id: &NodeId, reason: String) {
        if self.cancel.is_cancelled() {
            return;
        }
        let _ = self.node_tx(id, &mut |n| {
            if n.status() != NodeStatus::Running {
                return Ok(DomainEvent::note(format!("node {} already settled", n.id())));
            }
            if n.attempts() < 2 {
                n.reset_for_retry()?;
                Ok(DomainEvent::note(format!("node {} gave no result ({reason}); retrying on another route", n.id())))
            } else {
                n.fail(reason.clone())
            }
        });
    }

    // ------------------------------------------------------------ reviewing

    async fn reviewing(self: &Arc<Self>, task: &Task) -> AppResult<()> {
        let cycle = task.review_cycle() + 1;
        let id = NodeId::parse(format!("n_review_r{}_c{}", task.revision(), cycle))?;
        let nodes = self.nodes()?;
        if !nodes.iter().any(|n| n.id() == &id) {
            let authored: Vec<&Node> = nodes.iter().filter(|n| n.kind() != NodeKind::Review && !n.plan().is_read_only() && n.status() == NodeStatus::Completed).collect();
            let mut scope: Vec<String> = vec![];
            for n in &authored {
                for p in n.plan().scope().patterns() {
                    if !scope.contains(p) {
                        scope.push(p.clone());
                    }
                }
            }
            if scope.is_empty() {
                scope.push("**".into());
            }
            let objective = format!(
                "Independently review the completed work for the task goal:\n{}\n\nReview the changes of: {}. Check correctness, regressions, security and missing tests. Submit `result_submit` with verdict APPROVE, REQUEST_CHANGES or BLOCK and concrete findings.",
                task.goal(),
                authored.iter().map(|n| n.plan().id()).collect::<Vec<_>>().join(", ")
            );
            NodeRepo::put(&*self.store, &self.at, &Node::review(task.revision(), cycle, nodes.len() as u32, objective, scope)?)?;
        }
        loop {
            if self.cancel.is_cancelled() {
                return Ok(());
            }
            let node = NodeRepo::get(&*self.store, &self.at, &id)?.ok_or_else(|| AppError::NotFound("review node".into()))?;
            match node.status() {
                NodeStatus::Running => {
                    // interrupted by a restart
                    self.node_tx(&id, &mut |n| {
                        n.reset_for_retry()?;
                        Ok(DomainEvent::note("review restarted after interruption"))
                    })?;
                }
                NodeStatus::Pending => {
                    if self.start_node(&id, task)? {
                        self.clone().run_node(id.clone()).await;
                    }
                }
                NodeStatus::Failed => {
                    self.note("review could not be completed; continuing to verification");
                    self.tx(&mut |t| t.review_approved())?;
                    return Ok(());
                }
                NodeStatus::Completed => return self.apply_verdict(task, &node),
            }
        }
    }

    fn apply_verdict(&self, task: &Task, review: &Node) -> AppResult<()> {
        let result = review.result();
        match result.and_then(|r| r.verdict()) {
            Some(Verdict::Approve) => {
                self.tx(&mut |t| t.review_approved())?;
            }
            Some(Verdict::RequestChanges | Verdict::Block) if task.can_repair() => {
                let findings = result.map(|r| r.findings().iter().map(|f| f.as_str().map(String::from).unwrap_or_else(|| f.to_string())).collect::<Vec<_>>()).unwrap_or_default();
                let summary = result.map(|r| r.summary().to_string()).unwrap_or_default();
                let nodes = self.nodes()?;
                let authored: Vec<&Node> = nodes.iter().filter(|n| review.id() != n.id() && n.kind() != NodeKind::Review && !n.plan().is_read_only()).collect();
                let mut scope: Vec<String> = review.plan().scope().patterns().to_vec();
                scope.dedup();
                let mut comps: Vec<String> = vec![];
                for n in &authored {
                    for c in n.plan().competencies() {
                        if !comps.contains(&c.as_str().to_string()) {
                            comps.push(c.as_str().to_string());
                        }
                    }
                }
                let objective = format!(
                    "Repair the findings of the independent review (task goal: {}).\nReview summary: {summary}\nFindings:\n{}",
                    task.goal(),
                    if findings.is_empty() { "- (none itemised; see the review summary)".into() } else { findings.iter().map(|f| format!("- {f}")).collect::<Vec<_>>().join("\n") }
                );
                let updated = self.tx(&mut |t| t.review_rejected())?;
                let repair = Node::repair(task.revision(), updated.review_cycle(), nodes.len() as u32, objective, scope, comps)?;
                NodeRepo::put(&*self.store, &self.at, &repair)?;
            }
            other => {
                self.note(format!("review verdict {other:?} not repairable (budget exhausted or incomplete); continuing with findings unresolved"));
                self.tx(&mut |t| t.review_approved())?;
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------ verifying

    async fn verifying(&self, task: &Task) -> AppResult<()> {
        let project = ProjectRepo::get(&*self.store, &self.at.project)?.ok_or_else(|| AppError::NotFound("project".into()))?;
        let commands: Vec<Vec<String>> = task.plan().map(|p| p.verification().to_vec()).unwrap_or_default();
        let mut checks = vec![];
        for argv in &commands {
            if self.cancel.is_cancelled() {
                return Ok(());
            }
            checks.push(self.run_check(argv, project.root()).await);
        }
        let t = self.tx(&mut |t| t.record_verification(checks.clone()))?;
        if t.verification_passed() {
            self.tx(&mut |t| t.begin_reconcile())?;
        } else if t.may_fix_verification() {
            let failed: Vec<String> = t
                .verification()
                .iter()
                .filter(|c| c.outcome() == CheckOutcome::Failed)
                .map(|c| format!("- `{}`: {} {}", c.command().map(|c| c.join(" ")).unwrap_or_else(|| c.name().into()), c.blocker().unwrap_or(""), c.extra().get("output_tail").and_then(|v| v.as_str()).unwrap_or("")))
                .collect();
            let prompt = format!(
                "Stage: verification. The runtime ran the planned verification and these checks failed:\n{}\n\nFix this: request a replan with `replan_request`, or submit `verification_submit` with the corrected commands, then end the turn.\n\n{}",
                failed.join("\n"),
                self.language_directive()
            );
            self.coordinator_turn(&prompt).await?;
        } else {
            self.note("verification still failing after the fix budget; reconciling with unverified items");
            self.tx(&mut |t| t.begin_reconcile())?;
        }
        Ok(())
    }

    async fn run_check(&self, argv: &[String], root: &Path) -> Check {
        let name = argv.join(" ");
        let (outcome, blocker, extra) = match argv.split_first() {
            None => ("failed", Some("empty command".to_string()), json!({})),
            Some((exe, args)) => {
                let mut cmd = tokio::process::Command::new(exe);
                cmd.args(args).current_dir(root).stdin(std::process::Stdio::null()).kill_on_drop(true);
                match tokio::time::timeout(self.cfg.verification_timeout, cmd.output()).await {
                    Err(_) => ("failed", Some("timeout".to_string()), json!({})),
                    Ok(Err(e)) => ("failed", Some(format!("cannot run: {e}")), json!({})),
                    Ok(Ok(out)) => {
                        let mut text = String::from_utf8_lossy(&out.stdout).to_string();
                        text.push_str(&String::from_utf8_lossy(&out.stderr));
                        let n = text.chars().count();
                        let tail: String = text.chars().skip(n.saturating_sub(2000)).collect();
                        (
                            if out.status.success() { "passed" } else { "failed" },
                            (!out.status.success()).then(|| format!("exit status {}", out.status.code().map_or("signal".into(), |c| c.to_string()))),
                            json!({"exit_code": out.status.code(), "output_tail": tail}),
                        )
                    }
                }
            }
        };
        let mut v = json!({"name": name, "outcome": outcome, "command": argv});
        if let Some(b) = blocker {
            v["blocker"] = json!(b);
        }
        if let (Some(o), Some(e)) = (v.as_object_mut(), extra.as_object()) {
            o.extend(e.clone());
        }
        serde_json::from_value(v).expect("check json is well-formed")
    }

    // ------------------------------------------------------------ reconciling

    async fn reconciling(&self, task: &Task) -> AppResult<()> {
        let nodes = self.nodes()?;
        let results: Vec<String> = nodes
            .iter()
            .filter(|n| n.status() == NodeStatus::Completed && n.kind() != NodeKind::Review)
            .map(|n| format!("- {}: {}", n.plan().id(), n.result().map(|r| r.summary()).unwrap_or("")))
            .collect();
        let review: Vec<String> = nodes
            .iter()
            .filter(|n| n.kind() == NodeKind::Review)
            .filter_map(|n| n.result())
            .map(|r| format!("- verdict {:?}: {}", r.verdict(), r.summary()))
            .collect();
        let checks: Vec<String> = task
            .verification()
            .iter()
            .map(|c| format!("- {}: {:?}{}", c.name(), c.outcome(), c.blocker().map(|b| format!(" ({b})")).unwrap_or_default()))
            .collect();
        let prompt = format!(
            "Task goal:\n{}{}\n\nStage: reconciliation. All work is finished.\nWorker results:\n{}\nReviews:\n{}\nVerification checks:\n{}\n\nCompare the results with the goal and call `synthesis_submit` with the final answer (list anything not verified). Do not stop before calling it.\n\n{}",
            task.goal(),
            self.inbox_text(),
            results.join("\n"),
            review.join("\n"),
            checks.join("\n"),
            self.language_directive()
        );
        self.coordinator_with_nudges(prompt, "reconciliation", &|t| t.state() == TaskState::Reconciling, "calling synthesis_submit").await
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn resources() -> Arc<Resources> {
        Arc::new(Resources::from_dirs(vec![PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../resources")]))
    }

    struct Run {
        fx: Fixture,
        rt: Arc<ScriptedRuntime>,
        at: TaskRef,
        orch: Arc<Orchestrator>,
        cancel: CancelToken,
    }

    fn setup(goal: &str, handler: impl Fn(&Ctx) + Send + Sync + 'static) -> Run {
        let fx = Fixture::new();
        let rt = ScriptedRuntime::new(fx.store.clone(), handler);
        let at = TaskService::new(fx.store.clone()).create_and_start(fx.project.id(), goal).unwrap();
        let cancel = CancelToken::new();
        let mut cfg = OrchestratorConfig::new("/tmp/cortex-test-home");
        cfg.poll = Duration::from_millis(10);
        let orch = Orchestrator::new(fx.store.clone(), Arc::new(rt.clone()), resources(), Arc::new(Notifier::new()), cfg, at.clone(), cancel.clone());
        Run { fx, rt, at, orch, cancel }
    }

    impl Run {
        async fn run(&self) {
            tokio::time::timeout(Duration::from_secs(30), self.orch.clone().run()).await.expect("driver finished");
        }
        fn task(&self) -> Task {
            TaskRepo::get(&*self.fx.store, &self.at).unwrap().unwrap()
        }
        fn nodes(&self) -> Vec<Node> {
            NodeRepo::list(&*self.fx.store, &self.at).unwrap()
        }
        fn node(&self, plan_id: &str) -> Node {
            self.nodes().into_iter().find(|n| n.plan().id() == plan_id).unwrap()
        }
    }

    fn two_step_plan(parallel: u32, verification: Value) -> Value {
        json!({"outcomes":[{"id":"o1","statement":"works"}],"max_parallel_workers":parallel,"verification":verification,
            "tasks":[
                {"id":"a","role":"general","objective":"do a","scope":["a/"],"competencies":["backend"]},
                {"id":"b","role":"general","objective":"do b","scope":["b/"]},
                {"id":"c","role":"general","objective":"do c","dependencies":["a","b"],"scope":["c/"]}]})
    }

    /// Standard happy-path script; `extra` runs first and may fully handle the turn by returning true.
    fn happy(plan: Value, order: Arc<Mutex<Vec<String>>>) -> impl Fn(&Ctx) + Send + Sync + 'static {
        move |c: &Ctx| {
            if c.is_coordinator() {
                match c.task().state() {
                    TaskState::Planning => c.plan(plan.clone()),
                    TaskState::Reconciling => c.synthesis(),
                    _ => {}
                }
            } else if c.req.stage == "review" {
                c.review("APPROVE", vec![]);
            } else {
                order.lock().unwrap().push(c.node().unwrap());
                c.ok_result();
            }
        }
    }

    #[tokio::test]
    async fn full_flow_runs_workers_in_dependency_order_respecting_max_parallel() {
        let order = Arc::new(Mutex::new(vec![]));
        let r = setup("Build the thing", happy(two_step_plan(1, json!([["true"]])), order.clone()));
        *r.rt.delay.lock().unwrap() = Duration::from_millis(40);
        r.run().await;
        let t = r.task();
        assert_eq!(t.state(), TaskState::Completed, "{:?}", t.failure());
        assert_eq!(t.synthesis().unwrap().text(), "all done");
        let o = order.lock().unwrap().clone();
        assert_eq!(o.len(), 3);
        assert_eq!(o[2], "c", "dependent runs last: {o:?}");
        assert_eq!(r.rt.max_active_workers.load(Ordering::SeqCst), 1, "max_parallel_workers=1 respected");
        assert!(r.nodes().iter().all(|n| n.status() == NodeStatus::Completed));
        assert_eq!(t.verification().len(), 1);
        assert!(t.verification_passed());
        assert_eq!(t.review_cycle(), 0);
    }

    #[tokio::test]
    async fn independent_nodes_run_concurrently_up_to_the_cap() {
        let order = Arc::new(Mutex::new(vec![]));
        let r = setup("Build", happy(two_step_plan(2, json!([])), order));
        *r.rt.delay.lock().unwrap() = Duration::from_millis(80);
        r.run().await;
        assert_eq!(r.task().state(), TaskState::Completed);
        assert_eq!(r.rt.max_active_workers.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn sessions_get_channels_instructions_and_are_revoked_and_recorded() {
        let order = Arc::new(Mutex::new(vec![]));
        let r = setup("Build", happy(two_step_plan(3, json!([])), order));
        r.run().await;
        let opened = r.rt.opened.lock().unwrap().clone();
        let coord = opened.iter().find(|o| o.role == SessionRole::Coordinator).unwrap();
        assert_eq!(coord.profile, "orchestrator");
        assert!(coord.system_prompt.contains("Runtime no-stop policy"));
        assert_eq!(coord.cwd, std::fs::canonicalize(r.fx.dir.path()).unwrap_or(r.fx.dir.path().to_path_buf()));
        let worker_a = opened.iter().find(|o| o.profile == "worker-general" && o.stage == "execution").unwrap();
        assert!(worker_a.system_prompt.contains("Worker communication language: English"));
        let reviewer = opened.iter().find(|o| o.stage == "review").unwrap();
        assert_eq!(reviewer.profile, "worker-code-reviewer");
        // secrets are 64 hex chars (32 bytes) and revoked after the sessions end
        for o in &opened {
            let secret = &o.mcp_env.iter().find(|(k, _)| k == "CORTEX_CHANNEL_SECRET").unwrap().1;
            assert_eq!(secret.len(), 64);
            let ch = ChannelId::parse(&o.mcp_env.iter().find(|(k, _)| k == "CORTEX_CHANNEL_ID").unwrap().1).unwrap();
            assert!(ChannelRepo::authenticate(&*r.fx.store, &r.at, &ch, secret).unwrap().is_none(), "revoked");
        }
        assert_eq!(r.rt.closed.load(Ordering::SeqCst), opened.len());
        let tr = TranscriptLog::read(&*r.fx.store, &r.at, "coordinator").unwrap();
        assert_eq!(tr[0]["kind"], "session_open");
        assert_eq!(tr[0]["role"], "coordinator");
        assert!(tr.iter().any(|e| e["kind"] == "prompt" && e["text"].as_str().unwrap().contains("Build")));
        assert!(tr.iter().any(|e| e["kind"] == "update" && e["update"]["content"]["text"] == "working"));
        assert!(tr.iter().all(|e| e["at"].is_string()));
        let view = TaskService::new(r.fx.store.clone()).view(&r.at).unwrap();
        assert!(view.messages.iter().any(|m| m.role == "coordinator" && m.text.contains("working")));
        assert_eq!(view.workers.len(), 4, "3 nodes + review");
        assert_eq!(view.workers.iter().filter(|w| w.kind == "review").count(), 1);
    }

    #[tokio::test]
    async fn worker_without_result_is_retried_once_on_a_different_route() {
        let r = setup("Build", |c: &Ctx| {
            if c.is_coordinator() {
                match c.task().state() {
                    TaskState::Planning => c.plan(json!({"tasks":[{"id":"a","role":"general","objective":"x","scope":["a/"]}]})),
                    TaskState::Reconciling => c.synthesis(),
                    _ => {}
                }
            } else if c.req.stage == "review" {
                c.review("APPROVE", vec![]);
            } else if c.req.session_id.ends_with("-a2") {
                c.ok_result();
            }
        });
        r.run().await;
        assert_eq!(r.task().state(), TaskState::Completed);
        let a = r.node("a");
        assert_eq!(a.attempts(), 2);
        assert_eq!(a.tried_routes().len(), 2);
        assert_ne!(a.tried_routes()[0], a.tried_routes()[1], "retry uses another route");
    }

    #[tokio::test]
    async fn node_failing_twice_triggers_a_replan_and_then_succeeds() {
        let r = setup("Build", |c: &Ctx| {
            if c.is_coordinator() {
                match c.task().state() {
                    TaskState::Planning if c.task().replans() == 0 => {
                        c.plan(json!({"tasks":[{"id":"bad","role":"general","objective":"x","scope":["a/"]}]}))
                    }
                    TaskState::Planning => {
                        assert!(c.prompt.contains("failed assignments") && c.prompt.contains("bad"), "{}", c.prompt);
                        c.plan(json!({"tasks":[{"id":"good","role":"general","objective":"y","scope":["b/"]}]}))
                    }
                    TaskState::Reconciling => c.synthesis(),
                    _ => {}
                }
            } else if c.req.stage == "review" {
                c.review("APPROVE", vec![]);
            } else if c.node().as_deref() == Some("good") {
                c.ok_result();
            }
        });
        r.run().await;
        let t = r.task();
        assert_eq!(t.state(), TaskState::Completed, "{:?}", t.failure());
        assert_eq!(t.replans(), 1);
        assert_eq!(r.node("bad").status(), NodeStatus::Failed);
        assert_eq!(r.node("bad").attempts(), 2);
    }

    #[tokio::test]
    async fn request_changes_spawns_a_repair_and_a_second_review() {
        let reviews = Arc::new(AtomicUsize::new(0));
        let rv = reviews.clone();
        let r = setup("Build", move |c: &Ctx| {
            if c.is_coordinator() {
                match c.task().state() {
                    TaskState::Planning => c.plan(json!({"tasks":[{"id":"a","role":"general","objective":"x","scope":["a/"],"competencies":["testing"]}]})),
                    TaskState::Reconciling => c.synthesis(),
                    _ => {}
                }
            } else if c.req.stage == "review" {
                if rv.fetch_add(1, Ordering::SeqCst) == 0 {
                    c.review("REQUEST_CHANGES", vec!["null deref in a/x.rs"]);
                } else {
                    c.review("APPROVE", vec![]);
                }
            } else {
                if c.node().as_deref() == Some("repair_r0_c1") {
                    assert!(c.prompt.contains("null deref in a/x.rs"), "{}", c.prompt);
                }
                c.ok_result();
            }
        });
        r.run().await;
        let t = r.task();
        assert_eq!(t.state(), TaskState::Completed, "{:?}", t.failure());
        assert_eq!(t.review_cycle(), 1);
        assert_eq!(reviews.load(Ordering::SeqCst), 2);
        let repair = r.node("repair_r0_c1");
        assert_eq!(repair.kind(), NodeKind::Repair);
        assert_eq!(repair.status(), NodeStatus::Completed);
        assert!(repair.plan().objective().contains("null deref"));
        assert_eq!(repair.plan().competencies().len(), 1, "inherits competencies of the authors");
        // second review used a different node id
        assert!(r.nodes().iter().any(|n| n.id().as_str() == "n_review_r0_c2"));
    }

    #[tokio::test]
    async fn review_budget_is_bounded_then_continues() {
        let r = setup("Build", |c: &Ctx| {
            if c.is_coordinator() {
                match c.task().state() {
                    TaskState::Planning => c.plan(json!({"tasks":[{"id":"a","role":"general","objective":"x","scope":["a/"]}]})),
                    TaskState::Reconciling => c.synthesis(),
                    _ => {}
                }
            } else if c.req.stage == "review" {
                c.review("BLOCK", vec!["still broken"]);
            } else {
                c.ok_result();
            }
        });
        r.run().await;
        let t = r.task();
        assert_eq!(t.state(), TaskState::Completed);
        assert_eq!(t.review_cycle(), MAX_REVIEW_CYCLES);
    }

    #[tokio::test]
    async fn failing_verification_gets_two_fix_turns_then_reconciles() {
        let fixes = Arc::new(AtomicUsize::new(0));
        let f = fixes.clone();
        let r = setup("Build", move |c: &Ctx| {
            if c.is_coordinator() {
                match c.task().state() {
                    TaskState::Planning => c.plan(json!({"verification":[["false"],["true"]],"tasks":[{"id":"a","role":"general","objective":"x","scope":["a/"]}]})),
                    TaskState::Verifying => {
                        assert!(c.prompt.contains("`false`"), "{}", c.prompt);
                        f.fetch_add(1, Ordering::SeqCst);
                    }
                    TaskState::Reconciling => {
                        assert!(c.prompt.contains("Failed"), "{}", c.prompt);
                        c.synthesis()
                    }
                    _ => {}
                }
            } else if c.req.stage == "review" {
                c.review("APPROVE", vec![]);
            } else {
                c.ok_result();
            }
        });
        r.run().await;
        let t = r.task();
        assert_eq!(t.state(), TaskState::Completed);
        assert_eq!(fixes.load(Ordering::SeqCst), 2);
        assert_eq!(t.verification_runs(), 3);
        assert!(!t.verification_passed());
        let view = TaskService::new(r.fx.store.clone()).view(&r.at).unwrap();
        assert_eq!(view.verification.len(), 2);
        assert_eq!(view.verification[0].outcome, "failed");
        assert_eq!(view.verification[1].outcome, "passed");
    }

    #[tokio::test]
    async fn verification_fix_by_replan_returns_to_planning() {
        let r = setup("Build", |c: &Ctx| {
            if c.is_coordinator() {
                match c.task().state() {
                    TaskState::Planning if c.task().replans() == 0 => {
                        c.plan(json!({"verification":[["false"]],"tasks":[{"id":"a","role":"general","objective":"x","scope":["a/"]}]}))
                    }
                    TaskState::Planning => c.plan(json!({"verification":[["true"]],"tasks":[{"id":"a","role":"general","objective":"x","scope":["a/"]}]})),
                    TaskState::Verifying => {
                        TaskRepo::update(&**c.store, &c.at, &mut |t| t.request_replan().map(|_| ())).unwrap();
                    }
                    TaskState::Reconciling => c.synthesis(),
                    _ => {}
                }
            } else if c.req.stage == "review" {
                c.review("APPROVE", vec![]);
            } else {
                c.ok_result();
            }
        });
        r.run().await;
        let t = r.task();
        assert_eq!(t.state(), TaskState::Completed, "{:?}", t.failure());
        assert_eq!(t.replans(), 1);
        assert!(t.verification_passed());
    }

    #[tokio::test]
    async fn direct_answer_completes_without_workers() {
        let r = setup("What is 2+2?", |c: &Ctx| c.answer("4"));
        r.run().await;
        let t = r.task();
        assert_eq!((t.state(), t.answer()), (TaskState::Completed, Some("4")));
        assert!(r.nodes().is_empty());
        let view = TaskService::new(r.fx.store.clone()).view(&r.at).unwrap();
        assert_eq!(view.answer.as_deref(), Some("4"));
    }

    #[tokio::test]
    async fn silent_coordinator_is_nudged_once_then_the_task_fails() {
        let r = setup("x", |_c: &Ctx| {});
        r.run().await;
        let t = r.task();
        assert_eq!(t.state(), TaskState::Failed);
        assert!(t.failure().unwrap().contains("without"));
        let prompts = r.rt.prompts.lock().unwrap();
        assert_eq!(prompts.len(), 2, "one turn plus one nudge");
        assert!(prompts[1].1.contains("ended without"));
    }

    #[tokio::test]
    async fn coordinator_question_waits_for_the_owner_and_the_answer_reaches_the_next_prompt() {
        let r = setup("Pick a db", |c: &Ctx| {
            if c.turn == 1 {
                c.ask("Postgres or sqlite?");
            } else {
                assert!(c.prompt.contains("Owner answer to your question \"Postgres or sqlite?\": sqlite"), "{}", c.prompt);
                c.answer("use sqlite");
            }
        });
        let svc = TaskService::new(r.fx.store.clone());
        let at = r.at.clone();
        let driver = tokio::spawn(r.orch.clone().run());
        // wait for WaitingUser with a pending question
        let view = loop {
            let v = svc.view(&at).unwrap();
            if v.state == "waiting_user" && v.pending_question.is_some() {
                break v;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(view.pending_question.unwrap().text, "Postgres or sqlite?");
        assert_eq!(r.rt.prompts.lock().unwrap().len(), 1, "driver is paused, not nudging");
        assert!(matches!(svc.send_message(&at, "sqlite").unwrap(), crate::services::SendOutcome::Answered(_)));
        tokio::time::timeout(Duration::from_secs(10), driver).await.unwrap().unwrap();
        assert_eq!(r.task().answer(), Some("use sqlite"));
    }

    #[tokio::test]
    async fn worker_question_pauses_that_worker_and_resumes_it_with_the_answer() {
        let r = setup("Build", |c: &Ctx| {
            if c.is_coordinator() {
                match c.task().state() {
                    TaskState::Planning => c.plan(json!({"tasks":[{"id":"a","role":"general","objective":"x","scope":["a/"]}]})),
                    TaskState::Reconciling => c.synthesis(),
                    _ => {}
                }
            } else if c.req.stage == "review" {
                c.review("APPROVE", vec![]);
            } else if c.turn == 1 {
                c.ask("Which port?");
            } else {
                assert!(c.prompt.contains("answered your question") && c.prompt.contains("8080"), "{}", c.prompt);
                c.ok_result();
            }
        });
        let svc = TaskService::new(r.fx.store.clone());
        let at = r.at.clone();
        let driver = tokio::spawn(r.orch.clone().run());
        let q = loop {
            if let Some(q) = svc.view(&at).unwrap().pending_question {
                break q;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(svc.get(&at).unwrap().state(), TaskState::WaitingUser);
        assert_eq!(r.node("a").status(), NodeStatus::Running, "worker is held, not failed or retried");
        svc.answer_question(&at, &QuestionId::parse(q.id).unwrap(), "8080").unwrap();
        tokio::time::timeout(Duration::from_secs(10), driver).await.unwrap().unwrap();
        let t = r.task();
        assert_eq!(t.state(), TaskState::Completed, "{:?}", t.failure());
        assert_eq!(r.node("a").attempts(), 1, "same session continued");
    }

    #[tokio::test]
    async fn stop_cancels_running_sessions_and_the_task() {
        let r = setup("Build", |c: &Ctx| {
            if c.is_coordinator() {
                if c.task().state() == TaskState::Planning {
                    c.plan(json!({"tasks":[{"id":"a","role":"general","objective":"x","scope":["a/"]}]}));
                }
            } else {
                c.ok_result();
            }
        });
        *r.rt.delay.lock().unwrap() = Duration::from_secs(30);
        let svc = TaskService::new(r.fx.store.clone());
        let driver = tokio::spawn(r.orch.clone().run());
        while r.rt.prompts.lock().unwrap().len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        r.cancel.cancel();
        svc.stop(&r.at).unwrap();
        tokio::time::timeout(Duration::from_secs(10), driver).await.unwrap().unwrap();
        assert_eq!(r.task().state(), TaskState::Cancelled);
        assert!(r.rt.cancels.load(Ordering::SeqCst) >= 1, "engine turn cancelled");
        assert_eq!(r.node("a").status(), NodeStatus::Failed);
        assert_eq!(r.rt.closed.load(Ordering::SeqCst), r.rt.opened.lock().unwrap().len());
    }

    #[tokio::test]
    async fn resumed_driver_restarts_interrupted_running_nodes() {
        let r = setup("Build", |c: &Ctx| {
            if c.is_coordinator() {
                if c.task().state() == TaskState::Reconciling {
                    c.synthesis();
                }
            } else if c.req.stage == "review" {
                c.review("APPROVE", vec![]);
            } else {
                c.ok_result();
            }
        });
        // simulate a crash: plan accepted, node left running with no session
        let plan = Plan::from_value(&json!({"tasks":[{"id":"a","role":"general","objective":"x","scope":["a/"]}]})).unwrap();
        TaskRepo::update(&*r.fx.store, &r.at, &mut |t| t.accept_plan(plan.clone()).map(|_| ())).unwrap();
        let mut n = nodes_from_plan(&plan).unwrap().remove(0);
        n.start(Route::new("claude-agent-acp", "opus", cortex_domain::Effort::Low).unwrap()).unwrap();
        NodeRepo::put(&*r.fx.store, &r.at, &n).unwrap();
        r.run().await;
        assert_eq!(r.task().state(), TaskState::Completed);
        assert_eq!(r.node("a").attempts(), 2);
    }
}
