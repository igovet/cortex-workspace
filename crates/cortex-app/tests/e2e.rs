//! End-to-end with REAL components: `App` + `FileStore` in a temp `CORTEX_HOME`, the real `AcpRuntime`
//! talking to cortex-acp's scripted `fake-engine`, and the real `cortex-tools-mcp` process as the MCP server.
//! The fake engine's scripted "models" call REAL tools, so every state change below is made by production
//! code paths (tools -> store -> orchestrator -> view). Nothing here touches the owner's real data home.
use cortex_app::*;
use cortex_domain::*;
use cortex_store::{FileStore, Home};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Once;
use std::time::{Duration, Instant};

// ------------------------------------------------------------------ harness

/// `<target>/<profile>/{fake-engine, cortex-tools-mcp}`; built once with the same cargo if missing.
fn binaries() -> (PathBuf, PathBuf) {
    static BUILD: Once = Once::new();
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap().parent().unwrap().to_path_buf(); // target/<profile>/deps/<test> -> target/<profile>
    let (engine, mcp) = (dir.join("fake-engine"), dir.join("cortex-tools-mcp"));
    BUILD.call_once(|| {
        let mut cmd = std::process::Command::new(env!("CARGO"));
        cmd.args(["build", "-p", "cortex-acp", "-p", "cortex-tools", "--bins"]);
        if dir.file_name().is_some_and(|n| n == "release") {
            cmd.arg("--release");
        }
        let status = cmd.status().expect("cargo build of the engine and MCP binaries");
        assert!(status.success(), "building fake-engine and cortex-tools-mcp failed");
    });
    assert!(engine.is_file() && mcp.is_file(), "missing {engine:?} / {mcp:?}");
    (engine, mcp)
}

struct World {
    home: tempfile::TempDir,
    project_dir: tempfile::TempDir,
    app: App,
    project: Project,
    engine_log: PathBuf,
}

fn tool(name: &str, args: Value) -> Value {
    json!({"tool": name, "args": args})
}

impl World {
    /// `script`: the fake engine script (see cortex-acp `fake-engine`).
    fn new(script: Value) -> World {
        // the models routing.json may pick for a claude-agent-acp connection
        Self::with_models(script, "opus,sonnet,haiku,fable,claude-sonnet-5")
    }

    /// `models`: what the fake engine advertises (`FAKE_ENGINE_MODELS`).
    fn with_models(script: Value, models: &str) -> World {
        let (engine, mcp) = binaries();
        let home = tempfile::tempdir().unwrap();
        let project_dir = tempfile::tempdir().unwrap();
        let cred = home.path().join("cred");
        std::fs::create_dir_all(&cred).unwrap();
        // First-run seeding writes the missing config from resources/config-defaults and never overwrites;
        // connections.json is written up-front so the claude engine launches the fake engine.
        let config = home.path().join("config");
        std::fs::create_dir_all(&config).unwrap();
        let conn = json!({"schema_version":1,"override_history":{},"connections":{"cn_e2e":{
            "id":"cn_e2e","name":"claude","engine":"claude-agent-acp","provider":"anthropic",
            "launch_command":[engine],
            "credential_ref":{"kind":"engine_native_dir","owned":false,"path":cred},
            "auth_mode":"native_account","state":"configured","max_concurrent_sessions":30,
            "endpoint":null,"key_kind":null,"qualified":true,
            "created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"}}});
        std::fs::write(config.join("connections.json"), serde_json::to_string_pretty(&conn).unwrap()).unwrap();
        let script_path = home.path().join("script.json");
        std::fs::write(&script_path, script.to_string()).unwrap();
        let engine_log = home.path().join("engine.log");

        let app = App::open_with(Home::new(home.path()), |rt, orch| {
            rt.mcp_command = mcp.clone();
            rt.mcp_args = vec![];
            rt.extra_env = vec![
                ("FAKE_ENGINE_SCRIPT".into(), script_path.to_string_lossy().into_owned()),
                ("FAKE_ENGINE_LOG".into(), engine_log.to_string_lossy().into_owned()),
                ("FAKE_ENGINE_MODELS".into(), models.into()),
            ];
            orch.poll = Duration::from_millis(40);
        })
        .expect("app opens on a fresh home");
        app.set_notify_interval(Duration::ZERO);
        let project = app.create_project("e2e", project_dir.path()).unwrap();
        World { home, project_dir, app, project, engine_log }
    }

    fn store(&self) -> FileStore {
        FileStore::new(Home::new(self.home.path()))
    }

    /// Polls the task view until `done(state)`; on timeout dumps everything useful and panics.
    fn wait_for(&self, at: &TaskRef, what: &str, done: impl Fn(&TaskView) -> bool) -> TaskView {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            let v = self.app.task_view(at).unwrap();
            if done(&v) {
                return v;
            }
            if Instant::now() > deadline || matches!(v.state.as_str(), "failed" | "cancelled") {
                panic!("timed out/failed waiting for {what}: state={} failure={:?}\nworkers={:#?}\n--- engine log ---\n{}", v.state, v.failure, v.workers, self.dump_log());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn dump_log(&self) -> String {
        let text = std::fs::read_to_string(&self.engine_log).unwrap_or_default();
        text.lines().map(|l| l.chars().take(400).collect::<String>()).collect::<Vec<_>>().join("\n")
    }

    fn task_dir(&self, at: &TaskRef) -> PathBuf {
        Home::new(self.home.path()).find_task_dir(at).expect("task dir")
    }
}

fn plan_args() -> Value {
    json!({"request_key":"e2e-plan","plan":{
        "outcomes":[{"id":"o1","statement":"hello.txt exists"}],
        "tasks":[
            {"id":"n1","role":"explorer","objective":"Look around the project","dependencies":[],"scope":["src/"],"model":"auto","competencies":["backend"]},
            {"id":"n2","role":"general","objective":"Create out/hello.txt","dependencies":["n1"],"scope":["out/"],"model":"auto","competencies":["backend"]}],
        "verification":[["true"]]}})
}

fn result_args(key: &str, summary: &str) -> Value {
    json!({"request_key":key,"summary":summary,"report":format!("# {summary}\n\nDone."),"checks":[],"objective_status":"complete"})
}

const COORD: &str = "Runtime no-stop policy";

fn happy_script() -> Value {
    json!({"rules":[
        // reviewer first: its brief says stage review
        {"match":"\"stage\":\"review\"","actions":[
            {"say":"reviewing"},
            tool("result_submit", json!({"request_key":"rv","summary":"Looks right","report":"# Review\n\nOK","checks":[],"verdict":"APPROVE","findings":[]}))]},
        {"match":"\"assignment_ref\":\"n_n1\"","actions":[
            {"say":"exploring"},
            tool("result_submit", result_args("n1-result", "Explored the project"))]},
        {"match":"\"assignment_ref\":\"n_n2\"","actions":[
            {"say":"writing"},
            tool("project_write", json!({"request_key":"n2-write","path":"out/hello.txt","content":"hello from e2e\n","expected_sha256":"absent"})),
            tool("result_submit", result_args("n2-result", "Wrote out/hello.txt"))]},
        {"system":COORD,"match":"Stage: planning","actions":[
            {"say":"planning"},
            tool("plan_submit", plan_args())]},
        {"system":COORD,"match":"Stage: reconciliation","actions":[
            {"say":"reconciling"},
            tool("synthesis_submit", json!({"text":"hello.txt was created and verified.","outcomes":[{"id":"o1","status":"done","evidence":"out/hello.txt exists"}]}))]}
    ],"default":[{"say":"unexpected prompt"}]})
}

fn channel_files(w: &World, at: &TaskRef) -> Vec<Value> {
    let dir = w.task_dir(at).join("channels");
    std::fs::read_dir(dir).unwrap().map(|e| serde_json::from_str(&std::fs::read_to_string(e.unwrap().path()).unwrap()).unwrap()).collect()
}

// ------------------------------------------------------------------ scenarios

#[test]
fn full_task_runs_through_real_tools_store_and_engine_processes() {
    let w = World::new(happy_script());
    let at = w.app.create_task(w.project.id(), "Create out/hello.txt with a greeting").unwrap();
    let v = w.wait_for(&at, "completion", |v| v.state == "completed");

    // task
    assert_eq!(v.synthesis.as_ref().unwrap().text, "hello.txt was created and verified.");
    assert_eq!(v.synthesis.as_ref().unwrap().outcomes[0].status, "done");
    assert!(v.verification.len() == 1 && v.verification[0].outcome == "passed", "{:?}", v.verification);

    // nodes (plan nodes + the reserved review), each with its result
    let store = w.store();
    let nodes = NodeRepo::list(&store, &at).unwrap();
    let ids: Vec<&str> = nodes.iter().map(|n| n.id().as_str()).collect();
    assert_eq!(ids.len(), 3, "{ids:?}");
    for n in &nodes {
        assert_eq!(n.status(), NodeStatus::Completed, "{} error={:?}\n{}", n.id(), n.error(), w.dump_log());
        assert!(n.result().is_some());
    }
    let review = nodes.iter().find(|n| n.kind() == NodeKind::Review).unwrap();
    assert_eq!(review.result().unwrap().verdict(), Some(Verdict::Approve));
    assert!(!ReportStore::list(&store, &at).unwrap().is_empty(), "result_submit published reports");

    // the project file was written by the real project_write tool
    let hello = w.project_dir.path().join("out/hello.txt");
    assert_eq!(std::fs::read_to_string(hello).unwrap(), "hello from e2e\n");

    // the explorer finished before the writer started (dependency order) -- from the events log
    let events = EventLog::read(&store, &at).unwrap();
    let pos = |pred: &dyn Fn(&DomainEvent) -> bool| events.iter().position(pred).unwrap();
    let completed = |id: &'static str| move |e: &DomainEvent| matches!(e, DomainEvent::NodeCompleted { node_id, .. } if node_id.as_str() == id);
    let started = |id: &'static str| move |e: &DomainEvent| matches!(e, DomainEvent::NodeStarted { node_id, .. } if node_id.as_str() == id);
    assert!(pos(&completed("n_n1")) < pos(&started("n_n2")));

    // transcripts: coordinator + one per worker session, with the real tool calls streamed from the engine
    let coord = TranscriptLog::read(&store, &at, "coordinator").unwrap();
    assert!(coord.iter().any(|e| e["kind"] == "update" && e["update"]["title"] == "mcp__cortex__plan_submit"), "plan_submit call is in the transcript");
    assert!(coord.iter().any(|e| e["kind"] == "update" && e["update"]["title"] == "mcp__cortex__synthesis_submit"));
    let w2 = TranscriptLog::read(&store, &at, "n_n2-a1").unwrap();
    assert!(w2.iter().any(|e| e["kind"] == "update" && e["update"]["title"] == "mcp__cortex__project_write"));
    assert!(v.messages.iter().any(|m| m.role == "coordinator" && m.text.contains("planning")));
    assert_eq!(v.workers.len(), 3);

    // every channel is revoked once its session ended
    let channels = channel_files(&w, &at);
    assert_eq!(channels.len(), 4, "coordinator + n1 + n2 + review");
    assert!(channels.iter().all(|c| c["revoked"] == true), "{channels:?}");

    // no leftover driver
    assert!(!w.app.is_running(&at));
}

#[test]
fn coordinator_question_waits_for_the_owner_and_the_answer_reaches_the_coordinator() {
    let script = json!({"rules":[
        {"system":COORD,"match":"Owner answer to your question \"Which database?\": sqlite","actions":[
            {"say":"thanks"},
            tool("answer_submit", json!({"request_key":"ans","text":"We will use sqlite."}))]},
        {"system":COORD,"match":"Stage: planning","actions":[
            tool("user_question_request", json!({"request_key":"q1","question":"Which database?","options":["sqlite","postgres"],"recommended":1}))]}
    ],"default":[{"say":"unexpected prompt"}]});
    let w = World::new(script);
    let at = w.app.create_task(w.project.id(), "Pick a database").unwrap();
    let v = w.wait_for(&at, "the question", |v| v.state == "waiting_user" && v.pending_question.is_some());
    let q = v.pending_question.unwrap();
    assert_eq!((q.text.as_str(), q.options.clone(), q.recommended.as_deref()), ("Which database?", vec!["sqlite".to_string(), "postgres".to_string()], Some("sqlite")));
    assert!(v.answer.is_none());

    w.app.answer_question(&at, &QuestionId::parse(q.id).unwrap(), "sqlite").unwrap();
    let v = w.wait_for(&at, "completion", |v| v.state == "completed");
    assert_eq!(v.answer.as_deref(), Some("We will use sqlite."));
    assert!(v.pending_question.is_none());
    assert!(v.questions.iter().all(|q| q.answer.as_deref() == Some("sqlite")));
    // one coordinator session served both turns
    let coord = TranscriptLog::read(&w.store(), &at, "coordinator").unwrap();
    assert_eq!(coord.iter().filter(|e| e["kind"] == "prompt").count(), 2);
    assert!(channel_files(&w, &at).iter().all(|c| c["revoked"] == true));
}

#[test]
fn review_changes_spawn_a_repair_through_real_tools_and_a_second_review_approves() {
    let finding = json!({"node":"n2","files":["out/hello.txt"],"fix":"also create out/fix.txt","cross_cutting":false});
    let review = |key: &str, verdict: &str, findings: Value| {
        json!({"request_key":key,"summary":format!("review {verdict}"),"report":"# Review","checks":[],"verdict":verdict,"findings":findings})
    };
    let mut script = happy_script();
    let rules = script["rules"].as_array_mut().unwrap();
    rules.insert(0, json!({"match":"n_review_r0_c1","actions":[tool("result_submit", review("rv1", "REQUEST_CHANGES", json!([finding])))]}));
    rules.insert(1, json!({"match":"n_review_r0_c2","actions":[tool("result_submit", review("rv2", "APPROVE", json!([])))]}));
    rules.insert(2, json!({"match":"\"assignment_ref\":\"n_repair_r0_c1\"","actions":[
        tool("project_write", json!({"request_key":"fix-write","path":"out/fix.txt","content":"fixed\n","expected_sha256":"absent"})),
        tool("result_submit", result_args("repair-result", "Created out/fix.txt"))]}));
    let w = World::new(script);
    let at = w.app.create_task(w.project.id(), "Create out/hello.txt with a greeting").unwrap();
    let v = w.wait_for(&at, "completion", |v| v.state == "completed");

    let nodes = NodeRepo::list(&w.store(), &at).unwrap();
    let by_id = |id: &str| nodes.iter().find(|n| n.id().as_str() == id).unwrap_or_else(|| panic!("node {id} in {:?}", nodes.iter().map(|n| n.id().to_string()).collect::<Vec<_>>()));
    assert_eq!(by_id("n_review_r0_c1").result().unwrap().verdict(), Some(Verdict::RequestChanges));
    assert_eq!(by_id("n_review_r0_c2").result().unwrap().verdict(), Some(Verdict::Approve));
    assert_eq!(by_id("n_repair_r0_c1").status(), NodeStatus::Completed);
    assert!(by_id("n_repair_r0_c1").plan().objective().contains("also create out/fix.txt"), "the findings reach the repair objective");
    assert_eq!(std::fs::read_to_string(w.project_dir.path().join("out/fix.txt")).unwrap(), "fixed\n");
    assert_eq!(std::fs::read_to_string(w.project_dir.path().join("out/hello.txt")).unwrap(), "hello from e2e\n");
    assert_eq!(w.app.list_tasks(w.project.id()).unwrap()[0].review_cycle(), 1);
    assert!(v.verification[0].outcome == "passed");
    assert!(channel_files(&w, &at).iter().all(|c| c["revoked"] == true));
}

#[test]
fn replan_through_the_real_tool_keeps_completed_nodes_and_supersedes_dropped_ones() {
    // First plan: n1 (ok) and n2 (never reports -> fails twice -> replan). Second plan keeps n1 and replaces n2 by n3.
    let plan2 = json!({"request_key":"e2e-plan-2","plan":{
        "outcomes":[{"id":"o1","statement":"hello.txt exists"}],
        "tasks":[
            {"id":"n1","role":"explorer","objective":"Look around the project","dependencies":[],"scope":["src/"],"model":"auto","competencies":["backend"]},
            {"id":"n3","role":"general","objective":"Create out/hello.txt","dependencies":["n1"],"scope":["out/"],"model":"auto","competencies":["backend"]}],
        "verification":[["true"]]}});
    let mut script = happy_script();
    let rules = script["rules"].as_array_mut().unwrap();
    // n2 only talks: no result_submit
    rules.insert(0, json!({"match":"\"assignment_ref\":\"n_n2\"","actions":[{"say":"I forgot to report"}]}));
    rules.insert(1, json!({"match":"\"assignment_ref\":\"n_n3\"","actions":[
        tool("project_write", json!({"request_key":"n3-write","path":"out/hello.txt","content":"hello from e2e\n","expected_sha256":"absent"})),
        tool("result_submit", result_args("n3-result", "Wrote out/hello.txt"))]}));
    // the replan prompt names the failed assignment
    rules.insert(2, json!({"system":COORD,"match":"The previous plan had failed assignments","actions":[tool("plan_submit", plan2)]}));
    let w = World::new(script);
    let at = w.app.create_task(w.project.id(), "Create out/hello.txt with a greeting").unwrap();
    let v = w.wait_for(&at, "completion", |v| v.state == "completed");
    let nodes = NodeRepo::list(&w.store(), &at).unwrap();
    let st = |id: &str| nodes.iter().find(|n| n.id().as_str() == id).map(|n| n.status());
    assert_eq!(st("n_n1"), Some(NodeStatus::Completed));
    assert_eq!(nodes.iter().find(|n| n.id().as_str() == "n_n1").unwrap().attempts(), 1, "completed work was kept, not re-run");
    assert_eq!(st("n_n2"), Some(NodeStatus::Failed));
    assert_eq!(st("n_n3"), Some(NodeStatus::Completed));
    assert!(w.project_dir.path().join("out/hello.txt").is_file());
    assert_eq!(v.workers.iter().filter(|x| x.kind == "review").count(), 1);
}

#[test]
fn stop_cancels_a_running_worker_process_and_revokes_every_channel() {
    let mut script = happy_script();
    script["rules"].as_array_mut().unwrap().insert(0, json!({"match":"\"assignment_ref\":\"n_n1\"","actions":[{"say":"thinking"},{"sleep_ms":60000}]}));
    let w = World::new(script);
    let at = w.app.create_task(w.project.id(), "Create out/hello.txt with a greeting").unwrap();
    w.wait_for(&at, "the explorer running", |v| v.workers.iter().any(|x| x.plan_id == "n1" && x.status == "running"));
    let t0 = Instant::now();
    w.app.stop_task(&at).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while w.app.is_running(&at) {
        assert!(Instant::now() < deadline, "driver did not stop: {}", w.dump_log());
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(t0.elapsed() < Duration::from_secs(15), "the sleeping engine turn was cancelled, not waited out");
    let v = w.app.task_view(&at).unwrap();
    assert_eq!(v.state, "cancelled");
    assert_eq!(v.workers.iter().find(|x| x.plan_id == "n1").unwrap().status, "failed");
    assert!(!w.project_dir.path().join("out/hello.txt").exists());
    assert!(channel_files(&w, &at).iter().all(|c| c["revoked"] == true));
}

#[test]
fn routes_the_engine_does_not_offer_fall_back_to_offered_ones_and_the_task_completes() {
    // The engine offers only sonnet and haiku: the preferred coordinator (opus) and whatever routing prefers
    // for the workers beyond that must be skipped, with a note per skipped route.
    let w = World::with_models(happy_script(), "sonnet,haiku");
    let at = w.app.create_task(w.project.id(), "Create out/hello.txt with a greeting").unwrap();
    let v = w.wait_for(&at, "completion", |v| v.state == "completed");
    assert_eq!(std::fs::read_to_string(w.project_dir.path().join("out/hello.txt")).unwrap(), "hello from e2e\n");

    let store = w.store();
    let events = EventLog::read(&store, &at).unwrap();
    let skipped: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            DomainEvent::Note { text, .. } if text.contains("skipped") => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert!(skipped.iter().any(|t| t.contains("claude-agent-acp/opus") && t.contains("not offered")), "{skipped:?}");

    let coord = TranscriptLog::read(&store, &at, "coordinator").unwrap();
    let open = coord.iter().find(|e| e["kind"] == "session_open").unwrap();
    assert!(open["route"].as_str().unwrap().contains("claude-agent-acp/sonnet"), "{open}");
    // every node ran on an offered model, none consumed more than one attempt
    for n in NodeRepo::list(&store, &at).unwrap() {
        let m = n.route().unwrap().model().to_string();
        assert!(m == "sonnet" || m == "haiku", "{} ran on {m}", n.id());
        assert_eq!((n.status(), n.attempts()), (NodeStatus::Completed, 1), "{}", n.id());
    }
    assert_eq!(v.workers.len(), 3);
}
