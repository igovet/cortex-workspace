use super::testkit::*;
use super::*;
use cortex_domain::testing::InMemoryStore;
use cortex_domain::{NodeStatus, QuestionSource, TaskState};
use serde_json::json;

fn sha(s: &str) -> String {
    crate::util::sha256_hex(s.as_bytes())
}

// ---------- channel / dispatch ----------

#[test]
fn only_implemented_tools_are_advertised() {
    for n in [
        "plan_submit", "answer_submit", "synthesis_submit", "verification_submit", "user_question_request", "replan_request",
        "task_get_context", "list_reports", "read_report", "create_draft", "read_draft", "draft_write", "write_report", "read_skill",
        "tools_discover", "project_read", "project_search", "project_glob", "project_git", "read_batch", "result_submit",
        "ask_question", "scope_request", "escalation_request", "project_write", "project_edit", "project_delete", "project_mkdir",
        "command_run", "command_status",
    ] {
        assert!(is_implemented_tool(n), "{n}");
    }
    for n in ["sprint_plan_submit", "read_capsule", "outside_command", "nope"] {
        assert!(!is_implemented_tool(n), "{n}");
    }
}

#[test]
fn revoked_channel_is_refused_on_every_call() {
    let k = Kit::new();
    let c = k.coordinator();
    ok(c.call("task_get_context", json!({})));
    ChannelRepo::revoke(&*k.store, &k.at, &c.channel_id()).unwrap();
    assert_eq!(code(c.call("task_get_context", json!({}))), "channel_revoked");
}

#[test]
fn roles_cannot_call_each_others_tools() {
    let k = Kit::executing();
    assert_eq!(code(k.writer().call("plan_submit", json!({"request_key":"k","plan":plan_json()}))), "tool_not_permitted");
    assert_eq!(code(k.coordinator().call("project_write", json!({"path":"a","content":"x","expected_sha256":"absent"}))), "tool_not_permitted");
}

// ---------- idempotency ----------

#[test]
fn same_request_key_returns_the_stored_result_without_reexecuting() {
    let k = Kit::new();
    let c = k.coordinator();
    let first = ok(c.call("plan_submit", json!({"request_key":"k1","plan":plan_json()})));
    assert_eq!(k.task().state(), TaskState::Executing);
    // A re-execution would now fail with invalid_state.
    let again = ok(c.call("plan_submit", json!({"request_key":"k1","plan":plan_json()})));
    assert_eq!(first, again);
    assert_eq!(code(c.call("plan_submit", json!({"request_key":"k2","plan":plan_json()}))), "invalid_state");
}

#[test]
fn receipts_are_scoped_to_the_channel_and_tool() {
    let k = Kit::executing();
    let w = k.writer();
    ok(w.call("project_mkdir", json!({"path":"d","request_key":"same"})));
    assert_eq!(code(w.call("project_git", json!({"kind":"status","request_key":"same"}))), "request_key_reused");
    let other = k.coordinator();
    // different channel => different actor => its own receipt
    ok(other.call("replan_request", json!({"reason":"r","request_key":"same"})));
}

// ---------- coordinator ----------

#[test]
fn plan_submit_accepts_plan_and_creates_nodes() {
    let k = Kit::new();
    let out = ok(k.coordinator().call("plan_submit", json!({"request_key":"k","plan":plan_json()})));
    assert!(out.text.contains("2 task"));
    assert_eq!(sj(&out)["state"], "executing");
    let t = k.task();
    assert_eq!(t.state(), TaskState::Executing);
    assert_eq!(t.plan().unwrap().tasks().len(), 2);
    assert_eq!(k.node("n_impl").status(), NodeStatus::Pending);
    assert!(k.node("n_look").plan().is_read_only());
    let events = EventLog::read(&*k.store, &k.at).unwrap();
    assert!(events.iter().any(|e| matches!(e, cortex_domain::DomainEvent::PlanAccepted { nodes: 2, .. })));
}

#[test]
fn plan_submit_maps_validation_and_state_errors() {
    let k = Kit::new();
    let c = k.coordinator();
    let mut bad = plan_json();
    bad["tasks"][0]["dependencies"] = json!(["ghost"]);
    let err = c.call("plan_submit", json!({"request_key":"k","plan":bad})).unwrap_err();
    match err {
        ToolError::Refused { code, hint, .. } => {
            assert_eq!(code, "invalid_plan");
            assert!(hint.contains("unknown dependency `ghost`"), "{hint}");
        }
        e => panic!("{e}"),
    }
    assert_eq!(k.task().state(), TaskState::Planning, "nothing changed");
    assert!(NodeRepo::list(&*k.store, &k.at).unwrap().is_empty(), "no orphan nodes");
    ok(c.call("plan_submit", json!({"request_key":"k2","plan":plan_json()})));
    assert_eq!(code(c.call("plan_submit", json!({"request_key":"k3","plan":plan_json()}))), "invalid_state");
}

#[test]
fn replan_keeps_completed_nodes_and_resets_the_rest() {
    let k = Kit::executing();
    k.node_mut("n_look", |n| n.complete(cortex_domain::WorkerResult::from_value(&json!({"summary":"s","report":"r"})).unwrap()).map(|_| ()));
    ok(k.coordinator().call("replan_request", json!({"reason":"scope changed","request_key":"rp"})));
    assert_eq!(k.task().state(), TaskState::Planning);
    assert_eq!(k.task().replans(), 1);
    ok(k.coordinator().call("plan_submit", json!({"request_key":"p2","plan":plan_json()})));
    assert_eq!(k.node("n_look").status(), NodeStatus::Completed, "completed work is not discarded");
    assert_eq!(k.node("n_impl").status(), NodeStatus::Pending, "unfinished nodes restart from the new plan");
}

#[test]
fn replan_supersedes_unfinished_nodes_missing_from_the_new_plan() {
    let k = Kit::executing();
    ok(k.coordinator().call("replan_request", json!({"reason":"r","request_key":"rp"})));
    let mut p = plan_json();
    p["tasks"].as_array_mut().unwrap().remove(1); // drop `look`
    ok(k.coordinator().call("plan_submit", json!({"request_key":"p2","plan":p})));
    assert_eq!(k.node("n_look").status(), NodeStatus::Failed);
    assert!(k.node("n_look").error().unwrap().contains("superseded"));
}

#[test]
fn replan_leaves_reserved_review_and_repair_nodes_untouched() {
    let k = Kit::executing();
    let review = Node::review(0, 1, 9, "check".into(), vec!["src/".into()]).unwrap();
    let repair = Node::repair(0, 1, 10, "fix".into(), vec!["src/".into()], vec![]).unwrap();
    for n in [&review, &repair] {
        NodeRepo::put(&*k.store, &k.at, n).unwrap();
    }
    ok(k.coordinator().call("replan_request", json!({"reason":"r","request_key":"rp"})));
    ok(k.coordinator().call("plan_submit", json!({"request_key":"p2","plan":plan_json()})));
    for id in ["n_review_r0_c1", "n_repair_r0_c1"] {
        assert_eq!(k.node(id).status(), NodeStatus::Pending, "{id} is runtime-owned");
    }
}

#[test]
fn answer_submit_completes_only_from_planning() {
    let k = Kit::new();
    let c = k.coordinator();
    assert!(code(c.call("answer_submit", json!({"text":"  ","request_key":"a0"}))).starts_with("invalid_arguments"));
    ok(c.call("answer_submit", json!({"text":"42","request_key":"a1"})));
    assert_eq!(k.task().state(), TaskState::Completed);
    assert_eq!(k.task().answer(), Some("42"));
    assert_eq!(code(c.call("answer_submit", json!({"text":"43","request_key":"a2"}))), "invalid_state");
}

#[test]
fn synthesis_submit_only_while_reconciling() {
    let k = Kit::executing();
    let c = k.coordinator();
    let args = |key: &str| json!({"text":"done","outcomes":[{"id":"o1","status":"done","evidence":"r_1"}],"not_verified":[{"item":"x","blocker":"b"}],"request_key":key});
    assert_eq!(code(c.call("synthesis_submit", args("s1"))), "invalid_state");
    k.task_mut(|t| t.begin_reconcile().map(|_| ()));
    ok(c.call("synthesis_submit", args("s2")));
    let t = k.task();
    assert_eq!(t.state(), TaskState::Completed);
    assert_eq!(t.synthesis().unwrap().outcomes().len(), 1);
    assert_eq!(t.synthesis().unwrap().not_verified().len(), 1);
}

#[test]
fn verification_submit_replaces_plan_verification() {
    let k = Kit::executing();
    let c = k.coordinator();
    ok(c.call("verification_submit", json!({"verification":[["cargo","test"],["cargo","clippy"]],"request_key":"v"})));
    assert_eq!(k.task().plan().unwrap().verification().len(), 2);
    assert!(code(c.call("verification_submit", json!({"verification":[[]],"request_key":"v2"}))).starts_with("invalid_arguments"));
}

#[test]
fn user_question_request_creates_questions_and_waits() {
    let k = Kit::new();
    let c = k.coordinator();
    let out = ok(c.call("user_question_request", json!({
        "request_key":"q","question":"Which DB?","options":["pg",{"label":"sqlite","detail":"embedded"}],"recommended":2,"description":"context"
    })));
    assert_eq!(k.task().state(), TaskState::WaitingUser);
    let qs = QuestionRepo::list(&*k.store, &k.at).unwrap();
    assert_eq!(qs.len(), 1);
    assert_eq!(qs[0].options(), ["pg", "sqlite"]);
    assert_eq!(qs[0].recommended(), Some("sqlite"));
    assert_eq!(qs[0].from(), &QuestionSource::Coordinator);
    assert!(qs[0].text().contains("Which DB?") && qs[0].text().contains("context"));
    assert_eq!(sj(&out)["question_ids"][0], qs[0].id().to_string());
}

#[test]
fn user_question_batch_creates_one_question_each() {
    let k = Kit::new();
    ok(k.coordinator().call("user_question_request", json!({"request_key":"q","questions":[
        {"question":"A?","options":["1","2"],"recommended":1},{"question":"B?","options":["x","y"],"recommended":2}]})));
    assert_eq!(QuestionRepo::list(&*k.store, &k.at).unwrap().len(), 2);
    assert_eq!(k.task().state(), TaskState::WaitingUser);
}

#[test]
fn user_question_needs_a_question_and_valid_recommendation() {
    let k = Kit::new();
    let c = k.coordinator();
    assert!(code(c.call("user_question_request", json!({"request_key":"q"}))).starts_with("invalid_arguments"));
    assert!(code(c.call("user_question_request", json!({"request_key":"q","question":"Q","options":["a","b"],"recommended":5}))).starts_with("invalid_arguments"));
    assert_eq!(k.task().state(), TaskState::Planning);
}

#[test]
fn task_get_context_summarizes_the_task() {
    let k = Kit::executing();
    k.node_mut("n_look", |n| n.complete(cortex_domain::WorkerResult::from_value(&json!({"summary":"found it","report":"long"})).unwrap()).map(|_| ()));
    k.coordinator().call("user_question_request", json!({"request_key":"q","question":"Q?","options":["a","b"],"recommended":1})).unwrap();
    let out = ok(k.coordinator().call("task_get_context", json!({})));
    let c = sj(&out);
    assert_eq!(c["goal"], "the goal");
    assert_eq!(c["state"], "waiting_user");
    assert_eq!(c["revision"], 0);
    assert_eq!(c["plan"]["tasks"].as_array().unwrap().len(), 2);
    let nodes = c["nodes"].as_array().unwrap();
    let look = nodes.iter().find(|n| n["id"] == "n_look").unwrap();
    assert_eq!(look["status"], "completed");
    assert_eq!(look["result"]["summary"], "found it");
    assert_eq!(c["pending_questions"].as_array().unwrap().len(), 1);
    assert!(c["reports"].is_array());
    assert_eq!(c["verification"][0][0], "true");
}

// ---------- reports & drafts ----------

#[test]
fn draft_to_report_flow() {
    let k = Kit::executing();
    let w = k.worker("worker-explorer", "execution", "look");
    let d = ok(w.call("create_draft", json!({"template":"investigation","request_key":"d"})));
    let id = sj(&d)["draft_id"].as_str().unwrap().to_string();
    let marker = sj(&d)["required_first_line"].as_str().unwrap().to_string();
    assert!(id.len() <= 14 && marker.contains(&id));
    assert!(sj(&d)["markdown"].as_str().unwrap().starts_with(&marker));
    // first line must stay
    assert_eq!(code(w.call("draft_write", json!({"draft_id":id,"content":"# no marker","request_key":"dw0"}))), "draft_marker_missing");
    ok(w.call("draft_write", json!({"draft_id":id,"content":format!("{marker}\n# Findings\nall good"),"request_key":"dw1"})));
    let r = ok(w.call("read_draft", json!({"draft_id":id})));
    assert!(r.text.contains("all good"));
    let rep = ok(w.call("write_report", json!({"title":"Findings","summary":"sum","author":"explorer","draft_id":id,"request_key":"wr"})));
    let rid = sj(&rep)["report_id"].as_str().unwrap().to_string();
    let listed = ok(k.coordinator().call("list_reports", json!({})));
    assert_eq!(sj(&listed)["reports"][0]["id"], rid.as_str());
    assert_eq!(sj(&listed)["reports"][0]["node"], "n_look");
    let read = ok(k.coordinator().call("read_report", json!({"report_id":rid})));
    assert!(read.text.contains("all good") && !read.text.contains("cortex-draft"));
    assert_eq!(code(k.coordinator().call("read_report", json!({"report_id":"r_unknown00000"}))), "not_found");
}

#[test]
fn read_report_pages_by_characters() {
    let k = Kit::new();
    let c = k.coordinator();
    let d = ok(c.call("create_draft", json!({"template":"general","request_key":"d"})));
    let id = sj(&d)["draft_id"].as_str().unwrap().to_string();
    let marker = sj(&d)["required_first_line"].as_str().unwrap().to_string();
    ok(c.call("draft_write", json!({"draft_id":id,"content":format!("{marker}\n0123456789"),"request_key":"w"})));
    let rep = ok(c.call("write_report", json!({"title":"T","summary":"S","author":"a","draft_id":id,"request_key":"r"})));
    let rid = sj(&rep)["report_id"].as_str().unwrap().to_string();
    let p1 = ok(c.call("read_report", json!({"report_id":rid,"start":0,"limit":4})));
    assert_eq!(sj(&p1)["content"], "0123");
    assert_eq!(sj(&p1)["next_start"], 4);
    let p2 = ok(c.call("read_report", json!({"report_id":rid,"start":4,"limit":100})));
    assert_eq!(sj(&p2)["content"], "456789");
    assert!(sj(&p2)["next_start"].is_null());
}

#[test]
fn write_report_needs_an_existing_draft() {
    let k = Kit::new();
    assert_eq!(code(k.coordinator().call("write_report", json!({"title":"T","summary":"S","author":"a","draft_id":"r_nodraft","request_key":"r"}))), "not_found");
    assert_eq!(code(k.coordinator().call("read_draft", json!({"draft_id":"r_nodraft"}))), "not_found");
}

#[test]
fn read_skill_serves_known_skills_only() {
    let k = Kit::new();
    let c = k.coordinator();
    let out = ok(c.call("read_skill", json!({"skill":"orchestrator"})));
    assert!(!out.text.is_empty());
    for bad in ["../agents/profiles", "nope-skill", "a/b", ""] {
        assert_eq!(code(c.call("read_skill", json!({"skill":bad}))), "skill_unavailable", "{bad}");
    }
}

#[test]
fn tools_discover_lists_and_fetches_offered_tools() {
    let k = Kit::new();
    let c = k.coordinator();
    let all = ok(c.call("tools_discover", json!({})));
    assert_eq!(sj(&all)["tools"][0]["name"], "project_read");
    assert_eq!(sj(&all)["tools"][0]["description"], "Read a file.");
    let one = ok(c.call("tools_discover", json!({"name":"project_read"})));
    assert_eq!(sj(&one)["tool"]["name"], "project_read");
    assert_eq!(code(c.call("tools_discover", json!({"name":"plan_submit"}))), "not_found");
}

// ---------- project reads ----------

#[test]
fn project_read_pages_lines_with_numbers_and_hash() {
    let k = Kit::executing();
    let body: String = (1..=5).map(|i| format!("line{i}\n")).collect();
    k.file("src/a.txt", &body);
    let w = k.writer();
    let out = ok(w.call("project_read", json!({"path":"src/a.txt","offset":2,"limit":2})));
    assert!(out.text.contains("2\tline2") && out.text.contains("3\tline3") && !out.text.contains("line4"));
    let s = sj(&out);
    assert_eq!((s["total_lines"].as_u64(), s["complete"].as_bool(), s["next_offset"].as_u64()), (Some(5), Some(false), Some(4)));
    assert_eq!(s["full_content_sha256"], sha(&body));
    let full = ok(w.call("project_read", json!({"path":"src/a.txt","line_numbers":false})));
    assert_eq!(sj(&full)["complete"], true);
    assert!(full.text.contains("line1\nline2"));
}

#[test]
fn project_read_lists_directories_and_reports_missing_paths() {
    let k = Kit::executing();
    k.file("src/a.txt", "x");
    k.file("src/sub/b.txt", "y");
    let w = k.writer();
    let d = ok(w.call("project_read", json!({"path":"src"})));
    assert_eq!(sj(&d)["entries"], json!(["a.txt", "sub/"]));
    let m = ok(w.call("project_read", json!({"path":"src/missing.txt"})));
    assert_eq!((sj(&m)["exists"].as_bool(), sj(&m)["sha256"].as_str()), (Some(false), Some("absent")));
}

#[test]
fn project_read_enforces_path_policy_and_binary_files() {
    let k = Kit::executing();
    let w = k.writer();
    assert_eq!(code(w.call("project_read", json!({"path":"../x"}))), "path_escape");
    assert_eq!(code(w.call("project_read", json!({"path":"/etc/passwd"}))), "path_outside_project");
    std::fs::write(k.root.path().join("bin.dat"), [0u8, 159, 146, 150]).unwrap();
    assert_eq!(code(w.call("project_read", json!({"path":"bin.dat"}))), "binary_file");
}

#[test]
fn project_search_finds_matches_with_context() {
    let k = Kit::executing();
    k.file("src/a.rs", "fn main() {}\nlet needle = 1;\nend\n");
    k.file("src/b.txt", "needle too\n");
    k.file(".git/x", "needle hidden\n");
    let w = k.worker("worker-explorer", "execution", "look");
    let out = ok(w.call("project_search", json!({"pattern":"needle","context_lines":1})));
    let m = sj(&out)["matches"].as_array().unwrap();
    assert_eq!(m.len(), 2, "{m:?}");
    assert_eq!(m[0]["path"], "src/a.rs");
    assert_eq!(m[0]["line"], 2);
    assert!(out.text.contains("src/a.rs:2:"));
    let only_rs = ok(w.call("project_search", json!({"pattern":"NEEDLE","ignore_case":true,"glob":"*.rs"})));
    assert_eq!(sj(&only_rs)["matches"].as_array().unwrap().len(), 1);
    let lit = ok(w.call("project_search", json!({"pattern":"fn main()","literal":true})));
    assert_eq!(sj(&lit)["matches"].as_array().unwrap().len(), 1);
    assert!(code(w.call("project_search", json!({"pattern":"("}))).starts_with("invalid_arguments"));
}

#[test]
fn project_glob_matches_patterns() {
    let k = Kit::executing();
    k.file("src/a.rs", "");
    k.file("src/deep/b.rs", "");
    k.file("README.md", "");
    let w = k.writer();
    let all = ok(w.call("project_glob", json!({"pattern":"**/*.rs"})));
    assert_eq!(sj(&all)["paths"], json!(["src/a.rs", "src/deep/b.rs"]));
    let top = ok(w.call("project_glob", json!({"pattern":"src/*.rs"})));
    assert_eq!(sj(&top)["paths"], json!(["src/a.rs"]));
    let name = ok(w.call("project_glob", json!({"pattern":"*.md"})));
    assert_eq!(sj(&name)["paths"], json!(["README.md"]));
}

fn git(dir: &std::path::Path, args: &[&str]) {
    let s = std::process::Command::new("git").args(["-c", "user.email=a@b", "-c", "user.name=n"]).args(args).current_dir(dir).output().unwrap();
    assert!(s.status.success(), "{args:?}: {}", String::from_utf8_lossy(&s.stderr));
}

#[test]
fn project_git_reads_only() {
    let k = Kit::executing();
    git(k.root.path(), &["init", "-q"]);
    k.file("a.txt", "one\n");
    git(k.root.path(), &["add", "."]);
    git(k.root.path(), &["commit", "-qm", "first"]);
    k.file("a.txt", "two\n");
    let w = k.worker("worker-explorer", "execution", "look");
    let g = |args: serde_json::Value| w.call("project_git", args);
    assert!(ok(g(json!({"kind":"status","request_key":"1"}))).text.contains("a.txt"));
    assert!(ok(g(json!({"kind":"diff","request_key":"2"}))).text.contains("+two"));
    assert!(ok(g(json!({"kind":"log","max_count":5,"request_key":"3"}))).text.contains("first"));
    assert!(ok(g(json!({"kind":"ls_files","request_key":"4"}))).text.contains("a.txt"));
    assert!(ok(g(json!({"kind":"blame","path":"a.txt","rev":"HEAD","request_key":"5"}))).text.contains("one"));
    assert!(ok(g(json!({"kind":"cat_file","rev":"HEAD","path":"a.txt","request_key":"6"}))).text.contains("one"));
    assert!(ok(g(json!({"kind":"show","request_key":"7"}))).text.contains("first"));
    assert_eq!(code(g(json!({"kind":"release_branch","rev":"main","request_key":"8"}))), "unsupported_kind");
    assert_eq!(code(g(json!({"kind":"log","rev":"--output=/tmp/x","request_key":"9"}))), "invalid_arguments:rev must not start with `-`");
    assert_eq!(code(g(json!({"kind":"cat_file","path":"a.txt","request_key":"10"}))), "invalid_arguments:cat_file needs rev and path");
    assert_eq!(code(g(json!({"kind":"ls_files","path":"../x","request_key":"11"}))), "path_escape");
}

#[test]
fn read_batch_runs_reads_and_reports_item_errors() {
    let k = Kit::executing();
    k.file("a.txt", "hello\n");
    let out = ok(k.writer().call("read_batch", json!({"calls":[
        {"id":"a","tool":"project_read","arguments":{"path":"a.txt"}},
        {"id":"b","tool":"project_read","arguments":{"path":"../nope"}},
        {"id":"c","tool":"read_capsule","arguments":{}}
    ]})));
    let r = sj(&out)["results"].as_array().unwrap();
    assert_eq!(r[0]["ok"], true);
    assert!(r[0]["text"].as_str().unwrap().contains("hello"));
    assert_eq!((r[1]["ok"].as_bool(), r[1]["error"]["code"].as_str()), (Some(false), Some("path_escape")));
    assert_eq!(r[2]["error"]["code"], "tool_not_implemented");
    assert_eq!(sj(&out)["incomplete"], true);
}

// ---------- worker: results & questions ----------

fn result_args(key: &str) -> serde_json::Value {
    json!({"summary":"did it","report":"# Report\nbody","checks":[{"name":"unit","outcome":"passed"}],
           "objective_status":"complete","request_key":key,"report_title":"My report"})
}

#[test]
fn result_submit_completes_the_node_and_publishes_the_report() {
    let k = Kit::executing();
    let w = k.writer();
    ok(w.call("result_submit", result_args("r1")));
    let n = k.node("n_impl");
    assert_eq!(n.status(), NodeStatus::Completed);
    assert_eq!(n.result().unwrap().summary(), "did it");
    let reps = ReportStore::list(&*k.store, &k.at).unwrap();
    assert_eq!(reps.len(), 1);
    assert_eq!((reps[0].title(), reps[0].summary()), ("My report", "did it"));
    assert_eq!(reps[0].node().unwrap().as_str(), "n_impl");
    assert_eq!(code(w.call("result_submit", result_args("r2"))), "invalid_state", "node already completed");
}

#[test]
fn result_submit_with_failed_assignment_fails_the_node() {
    let k = Kit::executing();
    let mut a = result_args("r1");
    a["assignment_outcome"] = json!("failed");
    a["blocker"] = json!({"kind":"missing_access","detail":"no network"});
    ok(k.writer().call("result_submit", a));
    let n = k.node("n_impl");
    assert_eq!(n.status(), NodeStatus::Failed);
    assert!(n.error().unwrap().contains("no network"));
}

#[test]
fn review_stage_result_needs_a_verdict() {
    let k = Kit::executing();
    let r = k.worker("worker-code-reviewer", "review", "look");
    assert_eq!(code(r.call("result_submit", result_args("r1"))), "verdict_required");
    let mut a = result_args("r2");
    a["verdict"] = json!("REQUEST_CHANGES");
    a["findings"] = json!([{"severity":"high","text":"bug"}]);
    ok(r.call("result_submit", a));
    let res = k.node("n_look");
    assert_eq!(res.result().unwrap().findings().len(), 1);
    assert!(res.result().unwrap().is_review());
}

#[test]
fn ask_question_records_a_node_question_and_waits_for_the_owner() {
    let k = Kit::executing();
    ok(k.writer().call("ask_question", json!({"request_key":"q","question":"Use A or B?","options":["A","B"],"recommended":1})));
    let qs = QuestionRepo::list(&*k.store, &k.at).unwrap();
    assert_eq!(qs.len(), 1);
    assert_eq!(qs[0].from(), &QuestionSource::Node(cortex_domain::NodeId::parse("n_impl").unwrap()));
    assert_eq!(qs[0].recommended(), Some("A"));
    assert_eq!(k.task().state(), TaskState::WaitingUser);
    // a second asker while the task already waits just records its question
    ok(k.worker("worker-explorer", "execution", "look").call("ask_question", json!({"request_key":"q2","question":"Why?","options":["a","b"],"recommended":2})));
    assert_eq!(QuestionRepo::list(&*k.store, &k.at).unwrap().len(), 2);
}

#[test]
fn scope_and_escalation_requests_become_owner_questions_with_events() {
    let k = Kit::executing();
    let w = k.writer();
    ok(w.call("scope_request", json!({"reason":"need infra","scope":["infra/","ci/"],"request_key":"s"})));
    let qs = QuestionRepo::list(&*k.store, &k.at).unwrap();
    assert!(qs[0].text().contains("infra/") && qs[0].text().contains("need infra"));
    ok(w.call("escalation_request", json!({"question":"Allow prod?","reason":"blocked","request_key":"e"})));
    assert_eq!(QuestionRepo::list(&*k.store, &k.at).unwrap().len(), 2);
    let notes = EventLog::read(&*k.store, &k.at).unwrap().into_iter().filter(|e| matches!(e, cortex_domain::DomainEvent::Note { .. })).count();
    assert_eq!(notes, 2);
}

// ---------- worker: project writes ----------

#[test]
fn project_write_creates_and_guards_overwrite_with_sha() {
    let k = Kit::executing();
    let w = k.writer();
    let o = ok(w.call("project_write", json!({"path":"src/new/f.txt","content":"v1","expected_sha256":"absent","request_key":"w1"})));
    assert_eq!(k.read("src/new/f.txt"), "v1");
    assert_eq!(sj(&o)["full_content_sha256"], sha("v1"));
    assert_eq!(code(w.call("project_write", json!({"path":"src/new/f.txt","content":"v2","expected_sha256":"absent","request_key":"w2"}))), "already_exists");
    assert_eq!(code(w.call("project_write", json!({"path":"src/new/f.txt","content":"v2","expected_sha256":sha("other"),"request_key":"w3"}))), "stale_content");
    assert_eq!(k.read("src/new/f.txt"), "v1");
    ok(w.call("project_write", json!({"path":"src/new/f.txt","content":"v2","expected_sha256":sha("v1"),"request_key":"w4"})));
    assert_eq!(k.read("src/new/f.txt"), "v2");
    assert_eq!(code(w.call("project_write", json!({"path":"f.txt","content":"v2","expected_sha256":sha("v1")}))), "stale_content", "missing file needs absent");
}

#[test]
fn project_write_supports_base64() {
    let k = Kit::executing();
    ok(k.writer().call("project_write", json!({"path":"b.bin","content":"AP8=","encoding":"base64","expected_sha256":"absent"})));
    assert_eq!(std::fs::read(k.root.path().join("b.bin")).unwrap(), vec![0u8, 255]);
    assert!(code(k.writer().call("project_write", json!({"path":"c.bin","content":"!!","encoding":"base64","expected_sha256":"absent"}))).starts_with("invalid_arguments"));
}

#[test]
fn writes_are_refused_outside_the_policy() {
    let k = Kit::executing();
    let w = k.writer();
    for (p, c) in [("../x", "path_escape"), ("/tmp/zzz", "path_outside_project"), (".git/config", "path_protected")] {
        assert_eq!(code(w.call("project_write", json!({"path":p,"content":"x","expected_sha256":"absent"}))), c, "{p}");
        assert_eq!(code(w.call("project_mkdir", json!({"path":p}))), c, "{p}");
    }
}

#[test]
fn read_only_profiles_and_nodes_cannot_write() {
    let k = Kit::executing();
    let explorer = k.worker("worker-explorer", "execution", "look");
    let args = json!({"path":"x.txt","content":"x","expected_sha256":"absent"});
    assert_eq!(code(explorer.call("project_write", args.clone())), "write_not_allowed");
    // a general worker whose plan node is read_only
    let k2 = Kit::new();
    let mut plan = plan_json();
    plan["tasks"][0]["read_only"] = json!(true);
    ok(k2.coordinator().call("plan_submit", json!({"request_key":"p","plan":plan})));
    k2.node_mut("n_impl", |n| n.start(cortex_domain::Route::new("e", "m", cortex_domain::Effort::Low).unwrap()).map(|_| ()));
    assert_eq!(code(k2.writer().call("project_write", args)), "read_only_node");
    assert!(!k2.root.path().join("x.txt").exists());
}

#[test]
fn project_edit_applies_exact_unique_replacements() {
    let k = Kit::executing();
    k.file("e.txt", "alpha beta\nbeta gamma\n");
    let w = k.writer();
    assert_eq!(code(w.call("project_edit", json!({"path":"e.txt","edits":[{"old_string":"beta","new_string":"B"}]}))), "edit_ambiguous");
    assert_eq!(code(w.call("project_edit", json!({"path":"e.txt","edits":[{"old_string":"zzz","new_string":"B"}]}))), "edit_not_found");
    assert_eq!(k.read("e.txt"), "alpha beta\nbeta gamma\n", "failed edits change nothing");
    let o = ok(w.call("project_edit", json!({"path":"e.txt","edits":[{"old_string":"alpha","new_string":"A"},{"old_string":"beta","new_string":"B","replace_all":true}]})));
    assert_eq!(k.read("e.txt"), "A B\nB gamma\n");
    assert_eq!(sj(&o)["replacements"], 3);
    assert_eq!(sj(&o)["full_content_sha256"], sha("A B\nB gamma\n"));
    // edits apply in order: the second sees the first's output; one failure aborts all
    assert_eq!(code(w.call("project_edit", json!({"path":"e.txt","edits":[{"old_string":"gamma","new_string":"G"},{"old_string":"gamma","new_string":"H"}]}))), "edit_not_found");
    assert_eq!(k.read("e.txt"), "A B\nB gamma\n");
    assert_eq!(code(w.call("project_edit", json!({"path":"missing.txt","edits":[{"old_string":"a","new_string":"b"}]}))), "not_found");
    assert!(code(w.call("project_edit", json!({"path":"e.txt","edits":[{"old_string":"","new_string":"b"}]}))).starts_with("invalid_arguments"));
}

#[test]
fn project_delete_needs_matching_sha_and_regular_file() {
    let k = Kit::executing();
    k.file("d.txt", "bye");
    k.file("dir/x", "");
    let w = k.writer();
    assert_eq!(code(w.call("project_delete", json!({"path":"d.txt","expected_sha256":sha("nope")}))), "stale_content");
    assert_eq!(code(w.call("project_delete", json!({"path":"dir","expected_sha256":sha("")}))), "not_a_file");
    ok(w.call("project_delete", json!({"path":"d.txt","expected_sha256":sha("bye")})));
    assert!(!k.root.path().join("d.txt").exists());
    assert_eq!(code(w.call("project_delete", json!({"path":"d.txt","expected_sha256":sha("bye")}))), "not_found");
}

#[test]
fn project_mkdir_creates_nested_dirs() {
    let k = Kit::executing();
    ok(k.writer().call("project_mkdir", json!({"path":"a/b/c"})));
    assert!(k.root.path().join("a/b/c").is_dir());
}

// ---------- commands ----------

#[test]
fn command_run_captures_exit_code_and_persists_the_receipt() {
    let k = Kit::executing();
    let w = k.writer();
    let o = ok(w.call("command_run", json!({"argv":["/bin/sh","-c","echo hi; echo oops >&2; exit 2"],"request_key":"c1"})));
    let s = sj(&o);
    assert_eq!(s["exit_code"], 2);
    assert!(s["stdout"].as_str().unwrap().contains("hi") && s["stderr"].as_str().unwrap().contains("oops"));
    let r = s["tool_call_ref"].as_str().unwrap().to_string();
    assert!(k.cmds.path().join(format!("{r}.json")).is_file());
    let st = ok(w.call("command_status", json!({"tool_call_ref":r})));
    assert_eq!(sj(&st)["exit_code"], 2);
    assert_eq!(sj(&st)["status"], "completed");
    // another channel cannot read it
    assert_eq!(code(k.coordinator().call("command_status", json!({"tool_call_ref":r}))), "tool_not_permitted");
    assert_eq!(code(k.worker("worker-build-verification", "execution", "look").call("command_status", json!({"tool_call_ref":r}))), "not_found");
}

#[test]
fn command_run_uses_project_cwd_and_enforces_policy() {
    let k = Kit::executing();
    k.file("sub/f", "");
    let w = k.writer();
    let o = ok(w.call("command_run", json!({"argv":["pwd"],"cwd":"sub","request_key":"c1"})));
    assert!(sj(&o)["stdout"].as_str().unwrap().trim_end().ends_with("/sub"));
    let root = ok(w.call("command_run", json!({"argv":["pwd"],"request_key":"c2"})));
    assert_eq!(sj(&root)["stdout"].as_str().unwrap().trim_end(), k.root.path().canonicalize().unwrap().to_str().unwrap());
    assert_eq!(code(w.call("command_run", json!({"argv":["pwd"],"cwd":"..","request_key":"c3"}))), "path_escape");
    assert_eq!(code(w.call("command_run", json!({"argv":["pwd"],"cwd":"/","request_key":"c4"}))), "path_outside_project");
    assert_eq!(code(w.call("command_run", json!({"argv":["/definitely/missing"],"request_key":"c5"}))), "spawn_failed");
}

#[test]
fn command_run_times_out_and_clamps_the_limit() {
    let k = Kit::executing();
    let o = ok(k.writer().call("command_run", json!({"argv":["sleep","30"],"timeout_seconds":1,"request_key":"c1"})));
    assert_eq!(sj(&o)["timed_out"], true);
    assert_eq!(sj(&o)["status"], "timed_out");
    assert_eq!(effective_timeout(None), 120);
    assert_eq!(effective_timeout(Some(99_999)), 1800);
    assert_eq!(effective_timeout(Some(7)), 7);
}

#[test]
fn command_status_for_unknown_refs_is_not_found() {
    let k = Kit::executing();
    assert_eq!(code(k.writer().call("command_status", json!({"tool_call_ref":"cmd_unknown"}))), "not_found");
    assert_eq!(code(k.writer().call("command_status", json!({"tool_call_ref":"../etc"}))), "not_found");
}

#[allow(dead_code)]
fn _unused(_: &InMemoryStore) {}

fn bwrap_works() -> bool {
    crate::tools::sandbox::find_bwrap().is_some_and(|b| {
        std::process::Command::new(b).args(["--ro-bind", "/", "/", "--dev", "/dev", "--", "true"]).status().is_ok_and(|s| s.success())
    })
}

#[test]
fn read_only_commands_cannot_modify_the_project() {
    if !bwrap_works() {
        eprintln!("skipped: bwrap unavailable");
        return;
    }
    let k = Kit::executing();
    let ex = k.worker("worker-explorer", "execution", "look");
    let o = ok(ex.call("command_run", json!({"argv":["/bin/sh","-c","touch pwned"],"request_key":"c1"})));
    assert_eq!(sj(&o)["sandbox"], "ReadOnly");
    assert_ne!(sj(&o)["exit_code"], 0, "{o:?}");
    assert!(sj(&o)["stderr"].as_str().unwrap().contains("Read-only file system"));
    assert!(!k.root.path().join("pwned").exists());
    // reads still work and /tmp is writable
    let r = ok(ex.call("command_run", json!({"argv":["/bin/sh","-c","touch /tmp/x && pwd"],"request_key":"c2"})));
    assert_eq!(sj(&r)["exit_code"], 0, "{r:?}");
    assert!(sj(&r)["stdout"].as_str().unwrap().contains(k.root.path().canonicalize().unwrap().to_str().unwrap()));
    // the writing worker is not sandboxed
    let w = ok(k.writer().call("command_run", json!({"argv":["touch","made"],"request_key":"c3"})));
    assert_eq!(sj(&w)["sandbox"], "None");
    assert!(k.root.path().join("made").exists());
}
