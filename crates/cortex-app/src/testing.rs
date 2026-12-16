//! Test support: in-memory store fixture and a scripted `AgentRuntime` whose handler simulates the
//! effects MCP tools would have (it mutates the store through domain methods).
use crate::runtime::*;
use crate::store::Store;
use cortex_domain::testing::InMemoryStore;
use cortex_domain::*;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

pub struct Ctx<'a> {
    pub store: &'a Arc<dyn Store>,
    pub at: TaskRef,
    pub channel: Channel,
    pub req: &'a SessionRequest,
    /// 1-based turn count of this session.
    pub turn: usize,
    pub prompt: &'a str,
}

impl Ctx<'_> {
    pub fn is_coordinator(&self) -> bool {
        self.req.role == SessionRole::Coordinator
    }
    pub fn node(&self) -> Option<String> {
        self.channel.node().map(|n| n.plan_id().to_string())
    }
    pub fn task(&self) -> Task {
        TaskRepo::get(&**self.store, &self.at).unwrap().unwrap()
    }
    /// What the `plan_submit` tool does: accept the plan and let the domain reconcile the stored nodes.
    pub fn plan(&self, plan: Value) {
        let p = Plan::from_value(&plan).unwrap();
        let changes = reconcile_nodes(&NodeRepo::list(&**self.store, &self.at).unwrap(), &p).unwrap();
        for n in &changes.put {
            NodeRepo::put(&**self.store, &self.at, n).unwrap();
        }
        for id in &changes.supersede {
            NodeRepo::update(&**self.store, &self.at, id, &mut |n| n.fail(SUPERSEDED).map(|_| ())).unwrap();
        }
        TaskRepo::update(&**self.store, &self.at, &mut |t| t.accept_plan(p.clone()).map(|_| ())).unwrap();
    }
    /// A broken tool: the plan is accepted but no node is written.
    pub fn plan_without_nodes(&self, plan: Value) {
        let p = Plan::from_value(&plan).unwrap();
        TaskRepo::update(&**self.store, &self.at, &mut |t| t.accept_plan(p.clone()).map(|_| ())).unwrap();
    }
    pub fn result(&self, v: Value) {
        let id = self.channel.node().unwrap().clone();
        let r = WorkerResult::from_value(&v).unwrap();
        NodeRepo::update(&**self.store, &self.at, &id, &mut |n| n.complete(r.clone()).map(|_| ())).unwrap();
    }
    pub fn ok_result(&self) {
        self.result(json!({"summary":"done","report":"# r"}));
    }
    pub fn review(&self, verdict: &str, findings: Vec<&str>) {
        self.result(json!({"summary":"reviewed","report":"# r","verdict":verdict,"findings":findings}));
    }
    pub fn answer(&self, text: &str) {
        TaskRepo::update(&**self.store, &self.at, &mut |t| t.complete_with_answer(text).map(|_| ())).unwrap();
    }
    pub fn synthesis(&self) {
        let s = Synthesis::from_value(&json!({"text":"all done","outcomes":[]})).unwrap();
        TaskRepo::update(&**self.store, &self.at, &mut |t| t.complete_with_synthesis(s.clone()).map(|_| ())).unwrap();
    }
    pub fn ask(&self, text: &str) {
        let from = match self.channel.node() {
            Some(n) => QuestionSource::Node(n.clone()),
            None => QuestionSource::Coordinator,
        };
        let (q, _) = Question::ask(from, text, vec![], None).unwrap();
        QuestionRepo::create(&**self.store, &self.at, &q).unwrap();
        TaskRepo::update(&**self.store, &self.at, &mut |t| t.wait_for_user().map(|_| ())).unwrap();
    }
}

pub type Handler = Arc<dyn Fn(&Ctx) + Send + Sync>;
/// Decides whether opening a session fails with `RouteUnavailable` (returns the reason).
pub type Reject = Box<dyn Fn(&SessionRequest) -> Option<String> + Send + Sync>;

impl ScriptedRuntime {
    /// Opening a session fails with `RouteUnavailable` whenever `f` returns a reason.
    pub fn reject_when(&self, f: impl Fn(&SessionRequest) -> Option<String> + Send + Sync + 'static) {
        *self.reject.lock().unwrap() = Some(Box::new(f));
    }
}

pub struct ScriptedRuntime {
    store: Arc<dyn Store>,
    handler: Handler,
    pub opened: Mutex<Vec<SessionRequest>>,
    /// Every `open_session` call, including the rejected ones.
    pub attempted: Mutex<Vec<SessionRequest>>,
    pub reject: Mutex<Option<Reject>>,
    pub prompts: Mutex<Vec<(String, String)>>,
    pub cancels: AtomicUsize,
    pub closed: AtomicUsize,
    active: AtomicUsize,
    pub max_active_workers: AtomicUsize,
    pub delay: Mutex<Duration>,
    /// Delay of coordinator turns (cancellable).
    pub coordinator_delay: Mutex<Duration>,
}

impl ScriptedRuntime {
    pub fn new(store: Arc<dyn Store>, handler: impl Fn(&Ctx) + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            store,
            handler: Arc::new(handler),
            opened: Mutex::new(vec![]),
            attempted: Mutex::new(vec![]),
            reject: Mutex::new(None),
            prompts: Mutex::new(vec![]),
            cancels: AtomicUsize::new(0),
            closed: AtomicUsize::new(0),
            active: AtomicUsize::new(0),
            max_active_workers: AtomicUsize::new(0),
            delay: Mutex::new(Duration::from_millis(0)),
            coordinator_delay: Mutex::new(Duration::from_millis(0)),
        })
    }
}

impl AgentRuntime for Arc<ScriptedRuntime> {
    fn open_session(&self, req: SessionRequest) -> BoxFuture<'_, Result<Box<dyn AgentSession>, RuntimeError>> {
        Box::pin(async move {
            self.attempted.lock().unwrap().push(req.clone());
            let rejected = self.reject.lock().unwrap().as_ref().and_then(|f| f(&req));
            if let Some(reason) = rejected {
                return Err(RuntimeError::route_unavailable(req.route.clone(), reason));
            }
            self.opened.lock().unwrap().push(req.clone());
            Ok(Box::new(ScriptedSession { rt: self.clone(), req, turns: AtomicUsize::new(0), cancelled: Notify::new() }) as Box<dyn AgentSession>)
        })
    }
}

struct ScriptedSession {
    rt: Arc<ScriptedRuntime>,
    req: SessionRequest,
    turns: AtomicUsize,
    cancelled: Notify,
}

fn env(req: &SessionRequest, key: &str) -> String {
    req.mcp_env.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone()).unwrap_or_default()
}

impl AgentSession for ScriptedSession {
    fn prompt<'a>(&'a self, text: &'a str, on_event: OnEvent<'a>) -> BoxFuture<'a, Result<StopReason, RuntimeError>> {
        Box::pin(async move {
            let turn = self.turns.fetch_add(1, Ordering::SeqCst) + 1;
            let worker = self.req.role == SessionRole::Worker;
            if worker {
                let now = self.rt.active.fetch_add(1, Ordering::SeqCst) + 1;
                self.rt.max_active_workers.fetch_max(now, Ordering::SeqCst);
            }
            self.rt.prompts.lock().unwrap().push((self.req.session_id.clone(), text.to_string()));
            on_event(json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"working"}}));
            let delay = if worker { *self.rt.delay.lock().unwrap() } else { *self.rt.coordinator_delay.lock().unwrap() };
            let mut stop = StopReason::EndTurn;
            if !delay.is_zero() {
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = self.cancelled.notified() => stop = StopReason::Cancelled,
                }
            }
            if stop == StopReason::EndTurn {
                let at = TaskRef::new(ProjectId::parse(env(&self.req, "CORTEX_PROJECT_ID")).unwrap(), TaskId::parse(env(&self.req, "CORTEX_TASK_ID")).unwrap());
                let ch = ChannelId::parse(env(&self.req, "CORTEX_CHANNEL_ID")).unwrap();
                let channel = ChannelRepo::authenticate(&*self.rt.store, &at, &ch, &env(&self.req, "CORTEX_CHANNEL_SECRET"))
                    .unwrap()
                    .expect("channel must authenticate while the session is open");
                (self.rt.handler)(&Ctx { store: &self.rt.store, at, channel, req: &self.req, turn, prompt: text });
            }
            if worker {
                self.rt.active.fetch_sub(1, Ordering::SeqCst);
            }
            Ok(stop)
        })
    }
    fn cancel(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.rt.cancels.fetch_add(1, Ordering::SeqCst);
            self.cancelled.notify_one();
        })
    }
    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.rt.closed.fetch_add(1, Ordering::SeqCst);
        })
    }
}

fn fixture_json<T: serde::de::DeserializeOwned>(name: &str) -> T {
    let p = format!("{}/../cortex-domain/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
}

/// In-memory store seeded with settings and one project rooted in a temp dir.
pub struct Fixture {
    pub store: Arc<dyn Store>,
    pub project: Project,
    pub dir: tempfile::TempDir,
}

impl Fixture {
    pub fn new() -> Self {
        let store: Arc<dyn Store> = Arc::new(InMemoryStore::new());
        SettingsRepo::save_routing(&*store, &fixture_json::<Routing>("routing.json")).unwrap();
        SettingsRepo::save_connections(&*store, &fixture_json::<Connections>("connections.json")).unwrap();
        SettingsRepo::save_defaults(&*store, &fixture_json::<Defaults>("defaults.json")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let project = Project::create("proj", dir.path()).unwrap();
        ProjectRepo::create(&*store, &project).unwrap();
        Self { store, project, dir }
    }
}
