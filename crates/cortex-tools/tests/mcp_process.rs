//! Spawns the real `cortex-tools-mcp` binary and drives it over stdio JSON-RPC.
use cortex_domain::*;
use cortex_store::{FileStore, Home};
use cortex_tools::{mcp_env, ENV_RESOURCES};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};

struct World {
    _home: tempfile::TempDir,
    root: tempfile::TempDir,
    store: FileStore,
    at: TaskRef,
}

fn world() -> World {
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let store = FileStore::new(Home::new(home.path()));
    let project = Project::create("p", root.path()).unwrap();
    ProjectRepo::create(&store, &project).unwrap();
    let (mut task, _) = Task::create(project.id().clone(), "t", "goal", TaskOptions::default()).unwrap();
    task.start_planning().unwrap();
    TaskRepo::create(&store, &task).unwrap();
    let at = TaskRef::new(project.id().clone(), task.id().clone());
    World { _home: home, root, store, at }
}

fn spawn(w: &World, channel: &ChannelId, secret: &str) -> Child {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_cortex-tools-mcp"));
    cmd.env_clear().stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    for (k, v) in mcp_env(w._home.path(), &w.at, channel, secret) {
        cmd.env(k, v);
    }
    cmd.env(ENV_RESOURCES, concat!(env!("CARGO_MANIFEST_DIR"), "/../../resources"));
    cmd.spawn().unwrap()
}

struct Rpc {
    child: Child,
    out: BufReader<std::process::ChildStdout>,
    n: u64,
}
impl Rpc {
    fn new(mut child: Child) -> Rpc {
        let out = BufReader::new(child.stdout.take().unwrap());
        Rpc { child, out, n: 0 }
    }
    fn req(&mut self, method: &str, params: Value) -> Value {
        self.n += 1;
        let line = json!({"jsonrpc":"2.0","id":self.n,"method":method,"params":params});
        let stdin = self.child.stdin.as_mut().unwrap();
        writeln!(stdin, "{line}").unwrap();
        stdin.flush().unwrap();
        let mut buf = String::new();
        self.out.read_line(&mut buf).unwrap();
        serde_json::from_str(&buf).unwrap_or_else(|e| panic!("stdout must be JSON-RPC only: {e}: {buf:?}"))
    }
    fn call(&mut self, name: &str, args: Value) -> Value {
        self.req("tools/call", json!({"name":name,"arguments":args}))
    }
    fn tool_names(&mut self) -> Vec<String> {
        let r = self.req("tools/list", json!({}));
        r["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect()
    }
}

fn init(rpc: &mut Rpc) {
    let r = rpc.req("initialize", json!({"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}));
    assert_eq!(r["result"]["serverInfo"]["name"], "cortex");
}

fn coordinator(w: &World) -> Rpc {
    let ch = Channel::coordinator();
    ChannelRepo::create(&w.store, &w.at, &ch, "s3").unwrap();
    let mut rpc = Rpc::new(spawn(w, ch.id(), "s3"));
    init(&mut rpc);
    rpc
}

fn plan() -> Value {
    json!({"outcomes":[{"id":"o1","statement":"x"}],"verification":[["true"]],"tasks":[
        {"id":"impl","role":"general","objective":"do","dependencies":[],"scope":["src/"],"model":"auto","competencies":["backend"]},
        {"id":"look","role":"explorer","objective":"see","dependencies":[],"scope":["src/"],"model":"auto","competencies":["testing"]}]})
}

#[test]
fn catalogues_differ_by_role_and_profile() {
    let w = world();
    let mut c = coordinator(&w);
    let coord = c.tool_names();
    assert!(coord.contains(&"plan_submit".to_string()) && coord.contains(&"user_question_request".to_string()));
    assert!(!coord.contains(&"project_write".to_string()) && !coord.contains(&"result_submit".to_string()));
    assert!(!coord.iter().any(|n| n.starts_with("sprint_")), "unimplemented tools are not advertised");

    let node = NodeId::from_plan("impl").unwrap();
    let mut names = std::collections::HashMap::new();
    for profile in ["worker-general", "worker-explorer"] {
        let ch = Channel::worker(profile, "execution", node.clone()).unwrap();
        ChannelRepo::create(&w.store, &w.at, &ch, "ws").unwrap();
        let mut rpc = Rpc::new(spawn(&w, ch.id(), "ws"));
        init(&mut rpc);
        names.insert(profile, rpc.tool_names());
    }
    let (general, explorer) = (&names["worker-general"], &names["worker-explorer"]);
    for t in ["project_write", "project_edit", "command_run", "result_submit", "ask_question"] {
        assert!(general.contains(&t.to_string()), "general lacks {t}");
    }
    assert!(explorer.contains(&"project_read".to_string()) && explorer.contains(&"result_submit".to_string()));
    for t in ["project_write", "project_edit", "project_delete", "project_mkdir"] {
        assert!(!explorer.contains(&t.to_string()), "explorer must not offer {t}");
    }
    assert!(!general.contains(&"plan_submit".to_string()));
}

#[test]
fn plan_submit_then_worker_result_persist_to_disk() {
    let w = world();
    let mut c = coordinator(&w);
    let r = c.call("plan_submit", json!({"request_key":"k","plan":plan()}));
    assert_eq!(r["result"]["isError"], false, "{r}");
    let task = TaskRepo::get(&w.store, &w.at).unwrap().unwrap();
    assert_eq!(task.state(), TaskState::Executing);
    assert_eq!(NodeRepo::list(&w.store, &w.at).unwrap().len(), 2);
    // a repeated key replays without error even though the task is no longer Planning
    let again = c.call("plan_submit", json!({"request_key":"k","plan":plan()}));
    assert_eq!(again["result"], r["result"]);
    // invalid args are rejected by the schema layer with -32602
    let bad = c.call("plan_submit", json!({"request_key":"k9"}));
    assert_eq!(bad["error"]["code"], -32602);

    // worker finishes its node
    NodeRepo::update(&w.store, &w.at, &NodeId::from_plan("impl").unwrap(), &mut |n| {
        n.start(Route::new("e", "m", Effort::Low).unwrap()).map(|_| ())
    })
    .unwrap();
    let ch = Channel::worker("worker-general", "execution", NodeId::from_plan("impl").unwrap()).unwrap();
    ChannelRepo::create(&w.store, &w.at, &ch, "ws").unwrap();
    let mut wk = Rpc::new(spawn(&w, ch.id(), "ws"));
    init(&mut wk);
    std::fs::create_dir_all(w.root.path().join("src")).unwrap();
    let wr = wk.call("project_write", json!({"path":"src/a.txt","content":"hi","expected_sha256":"absent"}));
    assert_eq!(wr["result"]["isError"], false, "{wr}");
    assert_eq!(std::fs::read_to_string(w.root.path().join("src/a.txt")).unwrap(), "hi");
    let res = wk.call("result_submit", json!({"summary":"done","report":"# r","checks":[],"objective_status":"complete","request_key":"r1"}));
    assert_eq!(res["result"]["isError"], false, "{res}");
    let node = NodeRepo::get(&w.store, &w.at, &NodeId::from_plan("impl").unwrap()).unwrap().unwrap();
    assert_eq!(node.status(), NodeStatus::Completed);
    // revoking the channel stops the live process
    ChannelRepo::revoke(&w.store, &w.at, ch.id()).unwrap();
    let denied = wk.call("project_read", json!({"path":"src/a.txt"}));
    assert_eq!(denied["error"]["data"]["code"], "channel_revoked");
}

#[test]
fn bad_secret_exits_3_with_clean_stdout() {
    let w = world();
    let ch = Channel::coordinator();
    ChannelRepo::create(&w.store, &w.at, &ch, "right").unwrap();
    let out = spawn(&w, ch.id(), "wrong").wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(3));
    assert!(out.stdout.is_empty(), "nothing but JSON-RPC may reach stdout");
    assert!(String::from_utf8_lossy(&out.stderr).contains("authentication failed"));
}

#[test]
fn missing_environment_exits_3() {
    let out = Command::new(env!("CARGO_BIN_EXE_cortex-tools-mcp")).env_clear().output().unwrap();
    assert_eq!(out.status.code(), Some(3));
    assert!(out.stdout.is_empty());
}
