//! Shared harness of the orchestrator tests: scripted runtime, a prepared task and the standard happy-path script.
use super::*;
pub(crate) use crate::testing::*;
pub(crate) use std::sync::atomic::{AtomicUsize, Ordering};

pub(crate) fn resources() -> Arc<Resources> {
    Arc::new(Resources::from_dirs(vec![PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../resources")]))
}

pub(crate) struct Run {
    pub fx: Fixture,
    pub rt: Arc<ScriptedRuntime>,
    pub at: TaskRef,
    pub orch: Arc<Orchestrator>,
    pub cancel: CancelToken,
}

pub(crate) fn setup(goal: &str, handler: impl Fn(&Ctx) + Send + Sync + 'static) -> Run {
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
    pub async fn run(&self) {
        tokio::time::timeout(Duration::from_secs(30), self.orch.clone().run()).await.expect("driver finished");
    }
    pub fn task(&self) -> Task {
        TaskRepo::get(&*self.fx.store, &self.at).unwrap().unwrap()
    }
    pub fn nodes(&self) -> Vec<Node> {
        NodeRepo::list(&*self.fx.store, &self.at).unwrap()
    }
    pub fn node(&self, plan_id: &str) -> Node {
        self.nodes().into_iter().find(|n| n.plan().id() == plan_id).unwrap()
    }
}

pub(crate) fn two_step_plan(parallel: u32, verification: Value) -> Value {
    json!({"outcomes":[{"id":"o1","statement":"works"}],"max_parallel_workers":parallel,"verification":verification,
        "tasks":[
            {"id":"a","role":"general","objective":"do a","scope":["a/"],"competencies":["backend"]},
            {"id":"b","role":"general","objective":"do b","scope":["b/"]},
            {"id":"c","role":"general","objective":"do c","dependencies":["a","b"],"scope":["c/"]}]})
}

/// Standard happy-path script; `extra` runs first and may fully handle the turn by returning true.
pub(crate) fn happy(plan: Value, order: Arc<Mutex<Vec<String>>>) -> impl Fn(&Ctx) + Send + Sync + 'static {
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
