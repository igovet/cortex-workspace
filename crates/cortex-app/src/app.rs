//! `App`: the facade the UI talks to. Owns the store, runtime, settings and the running drivers.
use crate::acp_runtime::{AcpRuntime, AcpRuntimeConfig, DEFAULT_MANIFEST};
use crate::error::{AppError, AppResult};
use crate::notify::Notifier;
use crate::orchestrator::{CancelToken, Orchestrator, OrchestratorConfig};
use crate::runtime::AgentRuntime;
use crate::services::{ProjectService, SendOutcome, SettingsService, TaskService};
use crate::store::Store;
use crate::view::TaskView;
use cortex_domain::*;
use cortex_store::{FileStore, Home, Resources};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub struct AppConfig {
    pub orchestrator: OrchestratorConfig,
}

struct Driver {
    cancel: CancelToken,
    join: tokio::task::JoinHandle<()>,
}

struct Inner {
    store: Arc<dyn Store>,
    runtime: Arc<dyn AgentRuntime>,
    resources: Arc<Resources>,
    notifier: Arc<Notifier>,
    cfg: AppConfig,
    handle: tokio::runtime::Handle,
    drivers: Mutex<HashMap<TaskRef, Driver>>,
    projects: ProjectService,
    tasks: TaskService,
}

#[derive(Clone)]
pub struct App {
    inner: Arc<Inner>,
    /// Keeps a runtime created by `App::open` alive.
    _rt: Option<Arc<tokio::runtime::Runtime>>,
}

impl App {
    pub fn new(store: Arc<dyn Store>, runtime: Arc<dyn AgentRuntime>, resources: Arc<Resources>, handle: tokio::runtime::Handle, cfg: AppConfig) -> App {
        App {
            inner: Arc::new(Inner {
                projects: ProjectService::new(store.clone()),
                tasks: TaskService::new(store.clone()),
                store,
                runtime,
                resources,
                notifier: Arc::new(Notifier::new()),
                cfg,
                handle,
                drivers: Mutex::new(HashMap::new()),
            }),
            _rt: None,
        }
    }

    /// Production wiring: file store in `home`, first-run config seeding from the bundled preset,
    /// ACP runtime, own tokio runtime; resumes tasks left in active states.
    pub fn open(home: Home) -> AppResult<App> {
        let resources = Arc::new(Resources::locate_in(&home));
        let user_home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
        SettingsService::seed_defaults(&home.config_dir(), &resources, &user_home, Path::new(DEFAULT_MANIFEST), None)?;
        let store = Arc::new(FileStore::new(home.clone()));
        let rt = Arc::new(tokio::runtime::Builder::new_multi_thread().enable_all().build()?);
        let runtime = Arc::new(AcpRuntime::new(store.clone(), AcpRuntimeConfig::new(home.root().join("runtime"))));
        let cfg = AppConfig { orchestrator: OrchestratorConfig::new(home.root()) };
        let mut app = App::new(store, runtime, resources, rt.handle().clone(), cfg);
        app._rt = Some(rt);
        app.resume_active_tasks()?;
        Ok(app)
    }

    pub fn subscribe(&self, f: impl Fn() + Send + Sync + 'static) {
        self.inner.notifier.subscribe(f);
    }

    pub fn list_projects(&self) -> AppResult<Vec<Project>> {
        self.inner.projects.list()
    }

    pub fn create_project(&self, name: &str, root: &Path) -> AppResult<Project> {
        let p = self.inner.projects.create(name, root)?;
        self.inner.notifier.notify();
        Ok(p)
    }

    pub fn list_tasks(&self, project: &ProjectId) -> AppResult<Vec<Task>> {
        self.inner.tasks.list(project)
    }

    pub fn create_task(&self, project: &ProjectId, goal: &str) -> AppResult<TaskRef> {
        let at = self.inner.tasks.create_and_start(project, goal)?;
        self.ensure_driver(&at);
        self.inner.notifier.notify();
        Ok(at)
    }

    pub fn task_view(&self, at: &TaskRef) -> AppResult<TaskView> {
        self.inner.tasks.view(at)
    }

    pub fn send_message(&self, at: &TaskRef, text: &str) -> AppResult<SendOutcome> {
        let out = self.inner.tasks.send_message(at, text)?;
        self.ensure_driver(at);
        self.inner.notifier.notify();
        Ok(out)
    }

    pub fn answer_question(&self, at: &TaskRef, question: &QuestionId, text: &str) -> AppResult<()> {
        self.inner.tasks.answer_question(at, question, text)?;
        self.ensure_driver(at);
        self.inner.notifier.notify();
        Ok(())
    }

    /// Cancels running sessions and the task.
    pub fn stop_task(&self, at: &TaskRef) -> AppResult<()> {
        if let Some(d) = self.inner.drivers.lock().unwrap().get(at) {
            d.cancel.cancel();
        }
        self.inner.tasks.stop(at)?;
        self.inner.notifier.notify();
        Ok(())
    }

    /// Restarts the driver of every task found in a non-terminal state.
    pub fn resume_active_tasks(&self) -> AppResult<usize> {
        let mut n = 0;
        for p in self.inner.projects.list()? {
            for t in self.inner.tasks.list(p.id())? {
                if !t.state().is_terminal() {
                    self.ensure_driver(&TaskRef::new(p.id().clone(), t.id().clone()));
                    n += 1;
                }
            }
        }
        Ok(n)
    }

    pub fn is_running(&self, at: &TaskRef) -> bool {
        self.inner.drivers.lock().unwrap().get(at).is_some_and(|d| !d.join.is_finished())
    }

    /// Waits for the driver of a task to finish (tests, shutdown).
    pub async fn join(&self, at: &TaskRef) {
        let d = self.inner.drivers.lock().unwrap().remove(at);
        if let Some(d) = d {
            let _ = d.join.await;
        }
    }

    fn ensure_driver(&self, at: &TaskRef) {
        let mut drivers = self.inner.drivers.lock().unwrap();
        if drivers.get(at).is_some_and(|d| !d.join.is_finished()) {
            return;
        }
        if self.inner.tasks.get(at).map(|t| t.state().is_terminal()).unwrap_or(true) {
            return;
        }
        let cancel = CancelToken::new();
        let orch = Orchestrator::new(
            self.inner.store.clone(),
            self.inner.runtime.clone(),
            self.inner.resources.clone(),
            self.inner.notifier.clone(),
            self.inner.cfg.orchestrator.clone(),
            at.clone(),
            cancel.clone(),
        );
        let join = self.inner.handle.spawn(orch.run());
        drivers.insert(at.clone(), Driver { cancel, join });
    }
}

impl From<AppError> for String {
    fn from(e: AppError) -> String {
        e.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    fn app_with(handler: impl Fn(&Ctx) + Send + Sync + 'static) -> (App, Fixture) {
        let fx = Fixture::new();
        let rt = ScriptedRuntime::new(fx.store.clone(), handler);
        let mut cfg = OrchestratorConfig::new("/tmp/cortex-test-home");
        cfg.poll = Duration::from_millis(10);
        let res = Arc::new(Resources::from_dirs(vec![PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../resources")]));
        let app = App::new(fx.store.clone(), Arc::new(rt), res, tokio::runtime::Handle::current(), AppConfig { orchestrator: cfg });
        (app, fx)
    }

    #[tokio::test]
    async fn create_task_runs_the_driver_and_notifies_subscribers() {
        let (app, fx) = app_with(|c: &Ctx| c.answer("42"));
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        app.subscribe(move || {
            h.fetch_add(1, Ordering::SeqCst);
        });
        assert!(app.create_project("bad", Path::new("/no/such/dir")).is_err());
        let p = app.create_project("p2", fx.dir.path()).unwrap();
        assert!(app.list_projects().unwrap().iter().any(|x| x.id() == p.id()));
        let at = app.create_task(p.id(), "Answer me").unwrap();
        app.join(&at).await;
        let v = app.task_view(&at).unwrap();
        assert_eq!((v.state.as_str(), v.answer.as_deref(), v.title.as_str()), ("completed", Some("42"), "Answer me"));
        assert_eq!(app.list_tasks(p.id()).unwrap().len(), 1);
        assert!(hits.load(Ordering::SeqCst) > 3, "state and transcript changes notify");
        assert!(!app.is_running(&at));
    }

    #[tokio::test]
    async fn follow_up_message_restarts_the_driver_and_stop_cancels() {
        let (app, fx) = app_with(|c: &Ctx| {
            if c.task().revision() == 0 {
                c.answer("first");
            } else {
                c.plan(json!({"tasks":[{"id":"a","role":"general","objective":"x","scope":["a/"]}]}));
            }
        });
        let at = app.create_task(fx.project.id(), "g").unwrap();
        app.join(&at).await;
        assert_eq!(app.task_view(&at).unwrap().answer.as_deref(), Some("first"));
        assert_eq!(app.send_message(&at, "more please").unwrap(), SendOutcome::Restarted);
        // the worker never reports, so the task keeps running until stopped
        tokio::time::timeout(Duration::from_secs(10), async {
            while app.task_view(&at).unwrap().workers.is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(app.is_running(&at));
        app.stop_task(&at).unwrap();
        app.join(&at).await;
        assert_eq!(app.task_view(&at).unwrap().state, "cancelled");
    }

    #[tokio::test]
    async fn resume_restarts_drivers_for_active_tasks() {
        let (app, fx) = app_with(|c: &Ctx| c.answer("resumed"));
        // a task created through the service has no driver yet (simulates an app restart)
        let at = TaskService::new(fx.store.clone()).create_and_start(fx.project.id(), "g").unwrap();
        assert_eq!(app.resume_active_tasks().unwrap(), 1);
        app.join(&at).await;
        assert_eq!(app.task_view(&at).unwrap().answer.as_deref(), Some("resumed"));
        assert_eq!(app.resume_active_tasks().unwrap(), 0);
    }
}
