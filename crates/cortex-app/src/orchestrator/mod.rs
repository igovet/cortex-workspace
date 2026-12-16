//! Per-task driver: coordinator turns, worker scheduling, review, verification, reconciliation.
//! It never decides domain rules: every transition goes through aggregate methods; tools (MCP) mutate
//! the store from the engine side and the driver observes the result by re-reading it after each turn.
//!
//! One module per phase: `planning`, `execution`, `review`, `verification`, `reconciliation`;
//! `sessions` holds the engine session lifecycle shared by all of them.
mod execution;
mod fallback;
mod planning;
mod reconciliation;
mod review;
mod sessions;
#[cfg(test)]
mod testkit;
mod verification;

use crate::error::AppResult;
use crate::notify::Notifier;
use crate::runtime::*;
use crate::services::{SettingsService, TaskService};
use crate::store::Store;
use crate::unusable::UnusableRoutes;
use cortex_domain::*;
use cortex_store::Resources;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;

#[derive(Clone)]
pub struct OrchestratorConfig {
    /// Data home handed to the MCP process (`CORTEX_HOME`).
    pub home: PathBuf,
    pub max_nudges: u32,
    /// Poll interval while waiting for tools/owner (the MCP process mutates the store out of process).
    pub poll: Duration,
    pub verification_timeout: Duration,
}

impl OrchestratorConfig {
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self { home: home.into(), max_nudges: 1, poll: Duration::from_millis(250), verification_timeout: Duration::from_secs(600) }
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

/// An open engine session of this task.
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
    /// Routes the engines could not open; shared by every driver of the `App`.
    unusable: UnusableRoutes,
    coordinator: tokio::sync::Mutex<Option<Arc<Live>>>,
    /// Open sessions, so a stop can cancel running turns.
    live: Mutex<Vec<Arc<Live>>>,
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
        Self::new_shared(store, runtime, resources, notifier, cfg, at, cancel, UnusableRoutes::new())
    }

    /// `new` with a route memory shared with other drivers (the `App` owns one for its lifetime).
    #[allow(clippy::too_many_arguments)]
    pub fn new_shared(
        store: Arc<dyn Store>,
        runtime: Arc<dyn AgentRuntime>,
        resources: Arc<Resources>,
        notifier: Arc<Notifier>,
        cfg: OrchestratorConfig,
        at: TaskRef,
        cancel: CancelToken,
        unusable: UnusableRoutes,
    ) -> Arc<Self> {
        Arc::new(Self {
            unusable,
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

}

#[cfg(test)]
mod tests {
    use super::testkit::*;
    use super::*;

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

}
