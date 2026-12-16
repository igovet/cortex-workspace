//! Shared fixtures for the tool unit tests: in-memory store + temp project dir.
use super::*;
use cortex_domain::testing::InMemoryStore;
use cortex_domain::{Channel, Effort, Node, Plan, Project, Route, Task, TaskOptions};
use serde_json::{json, Value};
use std::sync::Arc;

pub const SECRET: &str = "sekret";

pub struct Kit {
    pub store: Arc<InMemoryStore>,
    pub at: TaskRef,
    pub root: tempfile::TempDir,
    pub cmds: tempfile::TempDir,
}

pub fn plan_json() -> Value {
    json!({
        "outcomes":[{"id":"o1","statement":"works"}],
        "tasks":[
            {"id":"impl","role":"general","objective":"implement it","dependencies":[],"scope":["src/"],"model":"auto","competencies":["backend"]},
            {"id":"look","role":"explorer","objective":"look around","dependencies":[],"scope":["src/"],"model":"auto","competencies":[]}
        ],
        "verification":[["true"]]
    })
}

pub fn resources() -> Resources {
    Resources::from_dirs(vec![std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../resources")])
}

impl Kit {
    /// Task in `Planning`, project root = temp dir.
    pub fn new() -> Kit {
        let store = Arc::new(InMemoryStore::new());
        let root = tempfile::tempdir().unwrap();
        let project = Project::create("proj", root.path()).unwrap();
        ProjectRepo::create(&*store, &project).unwrap();
        let (mut task, _) = Task::create(project.id().clone(), "title", "the goal", TaskOptions::default()).unwrap();
        task.start_planning().unwrap();
        let at = TaskRef::new(project.id().clone(), task.id().clone());
        TaskRepo::create(&*store, &task).unwrap();
        Kit { store, at, root, cmds: tempfile::tempdir().unwrap() }
    }

    /// Accept the sample plan (task -> Executing) and start node `impl` and `look`.
    pub fn executing() -> Kit {
        let k = Kit::new();
        let plan = Plan::from_value(&plan_json()).unwrap();
        for n in cortex_domain::nodes_from_plan(&plan).unwrap() {
            NodeRepo::put(&*k.store, &k.at, &n).unwrap();
        }
        k.task_mut(|t| t.accept_plan(plan.clone()).map(|_| ()));
        for id in ["n_impl", "n_look"] {
            k.node_mut(id, |n| n.start(Route::new("e", "m", Effort::Low).unwrap()).map(|_| ()));
        }
        k
    }

    pub fn task_mut(&self, mut f: impl FnMut(&mut Task) -> Result<(), cortex_domain::DomainError>) {
        TaskRepo::update(&*self.store, &self.at, &mut f).unwrap();
    }
    pub fn node_mut(&self, id: &str, mut f: impl FnMut(&mut Node) -> Result<(), cortex_domain::DomainError>) {
        NodeRepo::update(&*self.store, &self.at, &NodeId::parse(id).unwrap(), &mut f).unwrap();
    }
    pub fn task(&self) -> Task {
        TaskRepo::get(&*self.store, &self.at).unwrap().unwrap()
    }
    pub fn node(&self, id: &str) -> Node {
        NodeRepo::get(&*self.store, &self.at, &NodeId::parse(id).unwrap()).unwrap().unwrap()
    }

    fn tools(&self, channel: Channel) -> CortexTools<InMemoryStore> {
        ChannelRepo::create(&*self.store, &self.at, &channel, SECRET).unwrap();
        let cfg = ToolConfig {
            task: self.at.clone(),
            channel: channel.id().clone(),
            secret: SECRET.into(),
            project_root: self.root.path().to_path_buf(),
            commands_dir: self.cmds.path().to_path_buf(),
            resources: resources(),
            offered: vec![cortex_mcp::ToolDef::new("project_read", "Read a file. More text.", json!({"type":"object"}))],
        };
        CortexTools::new(self.store.clone(), cfg).unwrap()
    }
    pub fn coordinator(&self) -> CortexTools<InMemoryStore> {
        self.tools(Channel::coordinator())
    }
    pub fn worker(&self, profile: &str, stage: &str, plan_id: &str) -> CortexTools<InMemoryStore> {
        self.tools(Channel::worker(profile, stage, NodeId::from_plan(plan_id).unwrap()).unwrap())
    }
    pub fn writer(&self) -> CortexTools<InMemoryStore> {
        self.worker("worker-general", "execution", "impl")
    }
    pub fn file(&self, rel: &str, content: &str) {
        let p = self.root.path().join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }
    pub fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.root.path().join(rel)).unwrap()
    }
}

pub fn ok(r: Result<ToolOutput, ToolError>) -> ToolOutput {
    r.unwrap_or_else(|e| panic!("expected success, got {e}"))
}
pub fn code(r: Result<ToolOutput, ToolError>) -> String {
    match r {
        Err(ToolError::Refused { code, .. }) => code,
        Err(ToolError::Invalid(m)) => format!("invalid_arguments:{m}"),
        Err(e) => panic!("unexpected {e}"),
        Ok(o) => panic!("expected refusal, got {}", o.text),
    }
}
pub fn sj(o: &ToolOutput) -> &Value {
    o.structured.as_ref().expect("structured output")
}
