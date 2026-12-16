//! Application services (use cases). They orchestrate aggregates through ports; rules live in the domain.
use crate::error::{AppError, AppResult};
use crate::store::Store;
use crate::view::*;
use cortex_domain::*;
use cortex_store::Resources;
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;


/// Session id of a worker attempt (transcript file name).
pub fn worker_session_id(node: &NodeId, attempt: u32) -> String {
    format!("{node}-a{attempt}")
}
pub const COORDINATOR_SESSION: &str = "coordinator";

// ------------------------------------------------------------------ projects

pub struct ProjectService {
    store: Arc<dyn Store>,
}

impl ProjectService {
    pub fn new(store: Arc<dyn Store>) -> Self {
        Self { store }
    }
    /// The root must exist and be a directory.
    pub fn create(&self, name: &str, root: &Path) -> AppResult<Project> {
        let meta = std::fs::metadata(root).map_err(|_| AppError::Invalid(format!("project root `{}` does not exist", root.display())))?;
        if !meta.is_dir() {
            return Err(AppError::Invalid(format!("project root `{}` is not a directory", root.display())));
        }
        let root = std::fs::canonicalize(root)?;
        let project = Project::create(name, root)?;
        ProjectRepo::create(&*self.store, &project)?;
        Ok(project)
    }
    pub fn list(&self) -> AppResult<Vec<Project>> {
        Ok(ProjectRepo::list(&*self.store)?)
    }
    pub fn get(&self, id: &ProjectId) -> AppResult<Project> {
        ProjectRepo::get(&*self.store, id)?.ok_or_else(|| AppError::NotFound(format!("project {id}")))
    }
}

// ------------------------------------------------------------------ tasks

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendOutcome {
    /// Stored for the coordinator's next prompt.
    Queued,
    /// The task was terminal and restarted as a new revision: the driver must be started.
    Restarted,
    /// The message answered the pending question.
    Answered(QuestionId),
}

pub struct TaskService {
    store: Arc<dyn Store>,
}

/// Title = first non-empty line of the goal, trimmed, at most 80 characters.
pub fn title_of(goal: &str) -> String {
    let line = goal.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    line.chars().take(80).collect::<String>().trim().to_string()
}

impl TaskService {
    pub fn new(store: Arc<dyn Store>) -> Self {
        Self { store }
    }

    pub fn list(&self, project: &ProjectId) -> AppResult<Vec<Task>> {
        Ok(TaskRepo::list(&*self.store, project)?)
    }

    pub fn get(&self, at: &TaskRef) -> AppResult<Task> {
        TaskRepo::get(&*self.store, at)?.ok_or_else(|| AppError::NotFound(format!("task {}", at.task)))
    }

    /// Applies a task transition and logs its event.
    pub fn transition(&self, at: &TaskRef, f: &mut dyn FnMut(&mut Task) -> Result<DomainEvent, DomainError>) -> AppResult<Task> {
        let mut ev = None;
        let t = TaskRepo::update(&*self.store, at, &mut |t| {
            ev = Some(f(t)?);
            Ok(())
        })?;
        if let Some(e) = ev {
            EventLog::append(&*self.store, at, &e)?;
        }
        Ok(t)
    }

    pub fn create_and_start(&self, project: &ProjectId, goal: &str) -> AppResult<TaskRef> {
        if ProjectRepo::get(&*self.store, project)?.is_none() {
            return Err(AppError::NotFound(format!("project {project}")));
        }
        let title = title_of(goal);
        let (task, ev) = Task::create(project.clone(), title, goal.trim(), TaskOptions::default())?;
        TaskRepo::create(&*self.store, &task)?;
        let at = TaskRef::new(project.clone(), task.id().clone());
        EventLog::append(&*self.store, &at, &ev)?;
        self.transition(&at, &mut |t| t.start_planning())?;
        Ok(at)
    }

    pub fn send_message(&self, at: &TaskRef, text: &str) -> AppResult<SendOutcome> {
        let text = text.trim();
        if text.is_empty() {
            return Err(AppError::Invalid("message must not be empty".into()));
        }
        let task = self.get(at)?;
        if task.state() == TaskState::WaitingUser {
            if let Some(q) = QuestionRepo::list(&*self.store, at)?.into_iter().find(|q| q.is_pending()) {
                let id = q.id().clone();
                EventLog::append(&*self.store, at, &DomainEvent::OwnerMessage { text: text.to_string(), at: chrono::Utc::now() })?;
                self.answer_question(at, &id, text)?;
                return Ok(SendOutcome::Answered(id));
            }
        }
        let restart = task.state().is_terminal();
        if restart {
            // Only completed/failed tasks continue as a new revision; the domain rejects cancelled ones.
            self.transition(at, &mut |t| t.follow_up())?;
        }
        EventLog::append(&*self.store, at, &DomainEvent::OwnerMessage { text: text.to_string(), at: chrono::Utc::now() })?;
        EventLog::push_inbox(&*self.store, at, &InboxMessage { at: chrono::Utc::now(), from: "owner".into(), text: text.to_string() })?;
        Ok(if restart { SendOutcome::Restarted } else { SendOutcome::Queued })
    }

    pub fn answer_question(&self, at: &TaskRef, qid: &QuestionId, text: &str) -> AppResult<()> {
        let mut ev = None;
        let q = QuestionRepo::update(&*self.store, at, qid, &mut |q| {
            ev = Some(q.answer(text.trim())?);
            Ok(())
        })?;
        if let Some(e) = ev {
            EventLog::append(&*self.store, at, &e)?;
        }
        if *q.from() == QuestionSource::Coordinator {
            let msg = format!("Owner answer to your question \"{}\": {}", q.text(), text.trim());
            EventLog::push_inbox(&*self.store, at, &InboxMessage { at: chrono::Utc::now(), from: "answer".into(), text: msg })?;
        }
        let none_pending = !QuestionRepo::list(&*self.store, at)?.iter().any(|q| q.is_pending());
        if none_pending && self.get(at)?.state() == TaskState::WaitingUser {
            self.transition(at, &mut |t| t.user_answered())?;
        }
        Ok(())
    }

    /// Cancels the task aggregate. Running sessions are stopped by the driver (see `App::stop_task`).
    pub fn stop(&self, at: &TaskRef) -> AppResult<()> {
        self.transition(at, &mut |t| t.cancel())?;
        Ok(())
    }

    pub fn view(&self, at: &TaskRef) -> AppResult<TaskView> {
        let task = self.get(at)?;
        let nodes = NodeRepo::list(&*self.store, at)?;
        let questions = QuestionRepo::list(&*self.store, at)?;
        let events = EventLog::read(&*self.store, at)?;

        let mut messages = vec![ChatMessage { role: "owner".into(), text: task.goal().to_string(), at: task.created_at().to_rfc3339() }];
        for e in &events {
            if let DomainEvent::OwnerMessage { text, at } = e {
                messages.push(ChatMessage { role: "owner".into(), text: text.clone(), at: at.to_rfc3339() });
            }
        }
        let transcript = TranscriptLog::read(&*self.store, at, COORDINATOR_SESSION)?;
        messages.extend(coordinator_messages(&transcript));
        messages.sort_by(|a, b| a.at.cmp(&b.at));

        let qv = |q: &Question| QuestionView {
            id: q.id().to_string(),
            from: match q.from() {
                QuestionSource::Coordinator => "coordinator".into(),
                QuestionSource::Node(n) => n.to_string(),
            },
            text: q.text().into(),
            options: q.options().to_vec(),
            recommended: q.recommended().map(String::from),
            answer: q.answer_text().map(String::from),
        };
        let questions: Vec<QuestionView> = questions.iter().map(qv).collect();
        let pending_question = questions.iter().find(|q| q.answer.is_none()).cloned();

        let workers = nodes
            .iter()
            .map(|n| {
                let transcript = TranscriptLog::read(&*self.store, at, &worker_session_id(n.id(), n.attempts())).unwrap_or_default();
                WorkerView {
                    node_id: n.id().to_string(),
                    plan_id: n.plan().id().into(),
                    kind: format!("{:?}", n.kind()).to_lowercase(),
                    role: n.plan().role().as_str().into(),
                    objective: n.plan().objective().into(),
                    status: format!("{:?}", n.status()).to_lowercase(),
                    route: n.route().map(|r| r.to_string()),
                    summary: n.result().map(|r| r.summary().to_string()),
                    error: n.error().map(String::from),
                    attempts: n.attempts(),
                    dependencies: n.plan().dependencies().to_vec(),
                    verdict: n.result().and_then(|r| r.verdict()).and_then(|v| serde_json::to_value(v).ok()).and_then(|v| v.as_str().map(String::from)),
                    activity: tail_text(&transcript, 300),
                }
            })
            .collect();

        Ok(TaskView {
            id: task.id().to_string(),
            project_id: task.project_id().to_string(),
            title: task.title().into(),
            goal: task.goal().into(),
            state: task.state().as_str().into(),
            revision: task.revision(),
            failure: task.failure().map(String::from),
            messages,
            workers,
            plan: task.plan().and_then(|p| serde_json::to_value(p).ok()),
            pending_question,
            questions,
            answer: task.answer().map(String::from),
            synthesis: task.synthesis().map(|s| SynthesisView {
                text: s.text().into(),
                outcomes: s.outcomes().iter().map(|o| OutcomeView { id: o.id.clone(), status: o.status.clone(), evidence: o.evidence.clone() }).collect(),
                not_verified: s.not_verified().iter().map(|n| (n.item.clone(), n.blocker.clone())).collect(),
            }),
            verification: task
                .verification()
                .iter()
                .map(|c| CheckView {
                    name: c.name().into(),
                    outcome: serde_json::to_value(c.outcome()).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default(),
                    command: c.command().map(|c| c.to_vec()),
                    blocker: c.blocker().map(String::from),
                })
                .collect(),
        })
    }
}

/// Assistant text chunks of consecutive `agent_message_chunk` updates become one message.
pub fn coordinator_messages(transcript: &[Value]) -> Vec<ChatMessage> {
    let mut out = vec![];
    let mut cur: Option<(String, String)> = None;
    let flush = |cur: &mut Option<(String, String)>, out: &mut Vec<ChatMessage>| {
        if let Some((at, text)) = cur.take() {
            if !text.trim().is_empty() {
                out.push(ChatMessage { role: "coordinator".into(), text: text.trim().to_string(), at });
            }
        }
    };
    for e in transcript {
        let chunk = (e["kind"] == "update" && e["update"]["sessionUpdate"] == "agent_message_chunk")
            .then(|| e["update"]["content"]["text"].as_str())
            .flatten();
        match chunk {
            Some(t) => match &mut cur {
                Some((_, text)) => text.push_str(t),
                None => cur = Some((e["at"].as_str().unwrap_or("").to_string(), t.to_string())),
            },
            None => flush(&mut cur, &mut out),
        }
    }
    flush(&mut cur, &mut out);
    out
}

fn tail_text(transcript: &[Value], max: usize) -> String {
    let msgs = coordinator_messages(transcript);
    let last = msgs.last().map(|m| m.text.clone()).unwrap_or_default();
    let n = last.chars().count();
    last.chars().skip(n.saturating_sub(max)).collect()
}

// ------------------------------------------------------------------ settings

pub struct SettingsService {
    store: Arc<dyn Store>,
}

impl SettingsService {
    pub fn new(store: Arc<dyn Store>) -> Self {
        Self { store }
    }

    /// First run: seeds every missing file of `<config_dir>` from the bundled preset
    /// (`resources/config-defaults/*.json`) and generates `connections.json` (claude + codex, launch
    /// commands from the bundled manifest, else PATH). Existing files are never overwritten.
    /// Returns the files written.
    pub fn seed_defaults(
        config_dir: &Path,
        resources: &Resources,
        user_home: &Path,
        manifest: &Path,
        path_var: Option<&std::ffi::OsStr>,
    ) -> AppResult<Vec<String>> {
        std::fs::create_dir_all(config_dir)?;
        let mut written = vec![];
        let mut put = |name: &str, text: &str| -> AppResult<()> {
            let target = config_dir.join(name);
            if target.exists() {
                return Ok(());
            }
            let tmp = config_dir.join(format!(".{name}.tmp"));
            std::fs::write(&tmp, text)?;
            std::fs::rename(&tmp, &target)?;
            written.push(name.to_string());
            Ok(())
        };
        for name in ["routing.json", "routing-profiles.json", "defaults.json", "auxiliary-models.json", "model-availability.json"] {
            if config_dir.join(name).exists() {
                continue;
            }
            let text = resources.read(format!("config-defaults/{name}")).map_err(|e| AppError::Io(format!("{name}: {e}")))?;
            put(name, &text)?;
        }
        if !config_dir.join("connections.json").exists() {
            put("connections.json", &serde_json::to_string_pretty(&default_connections(user_home, manifest, path_var)).map_err(|e| AppError::Io(e.to_string()))?)?;
        }
        Ok(written)
    }

    pub fn language(&self) -> AppResult<String> {
        Ok(SettingsRepo::defaults(&*self.store)?.language().filter(|l| !l.is_empty()).unwrap_or("en").to_string())
    }

    pub fn coordinator_route(&self) -> AppResult<Route> {
        let (routing, conns, defaults) =
            (SettingsRepo::routing(&*self.store)?, SettingsRepo::connections(&*self.store)?, SettingsRepo::defaults(&*self.store)?);
        Ok(RouteResolver::new(&routing, &conns).coordinator(&defaults)?)
    }

    /// Ordered coordinator candidates (default first, then `coordinator_models`); see `RouteResolver`.
    pub fn coordinator_candidates(&self) -> AppResult<Vec<Route>> {
        let (routing, conns, defaults) =
            (SettingsRepo::routing(&*self.store)?, SettingsRepo::connections(&*self.store)?, SettingsRepo::defaults(&*self.store)?);
        Ok(RouteResolver::new(&routing, &conns).coordinator_candidates(&defaults))
    }

    /// Worker route for a plan node; tries `avoid` first and, when that leaves no route, repeats without it
    /// (the boolean tells whether the avoided routes had to be reused). `blocked` routes (known to be
    /// unusable) are never returned.
    pub fn node_route(&self, node: &PlanNode, avoid: Vec<Route>, blocked: Vec<Route>, goal: &str) -> AppResult<(Route, bool)> {
        let (routing, conns) = (SettingsRepo::routing(&*self.store)?, SettingsRepo::connections(&*self.store)?);
        let resolver = RouteResolver::new(&routing, &conns);
        let both: Vec<Route> = avoid.iter().chain(blocked.iter()).cloned().collect();
        match resolver.resolve(&RouteRequest::for_node(node, both, Some(goal))) {
            Ok(r) => Ok((r, false)),
            Err(_) if !avoid.is_empty() => Ok((resolver.resolve(&RouteRequest::for_node(node, blocked, Some(goal)))?, true)),
            Err(e) => Err(e.into()),
        }
    }
}

fn default_connections(user_home: &Path, manifest: &Path, path_var: Option<&std::ffi::OsStr>) -> Value {
    let now = chrono::Utc::now().to_rfc3339();
    let mut conns = serde_json::Map::new();
    for (engine, provider, cred, name) in [
        ("claude-agent-acp", "anthropic", ".claude", "claude"),
        ("codex-acp", "openai", ".codex", "codex"),
    ] {
        let launch = crate::acp_runtime::resolve_launch(engine, &Connections::default(), manifest, path_var)
            .map(|r| r.argv)
            .unwrap_or_else(|_| vec![engine.to_string()]);
        let id = format!("cn_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        conns.insert(
            id.clone(),
            serde_json::json!({
                "id": id, "name": name, "engine": engine, "provider": provider,
                "launch_command": launch,
                "credential_ref": {"kind": "engine_native_dir", "owned": false, "path": user_home.join(cred)},
                "auth_mode": "native_account", "state": "configured", "max_concurrent_sessions": 30,
                "endpoint": null, "key_kind": null, "qualified": true,
                "created_at": now, "updated_at": now,
            }),
        );
    }
    serde_json::json!({"schema_version": 1, "connections": conns, "override_history": {}})
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn repo() -> Resources {
        Resources::from_dirs(vec![std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../resources")])
    }

    #[test]
    fn seeds_missing_files_and_generates_connections() {
        let d = tempfile::tempdir().unwrap();
        let cfg = d.path().join("config");
        let manifest = d.path().join("engines.json");
        std::fs::write(&manifest, r#"{"claude-agent-acp":["/bin/sh","claude.js"],"codex-acp":["/bin/sh","codex.js"]}"#).unwrap();
        let w = SettingsService::seed_defaults(&cfg, &repo(), Path::new("/home/u"), &manifest, None).unwrap();
        assert_eq!(w.len(), 6);
        for f in ["routing.json", "routing-profiles.json", "defaults.json", "auxiliary-models.json", "model-availability.json", "connections.json"] {
            assert!(cfg.join(f).is_file(), "{f}");
        }
        let c: Connections = serde_json::from_str(&std::fs::read_to_string(cfg.join("connections.json")).unwrap()).unwrap();
        assert_eq!(c.connections.len(), 2);
        let claude = c.for_engine("claude-agent-acp").unwrap();
        assert_eq!(claude.launch_command, vec!["/bin/sh", "claude.js"]);
        assert_eq!(claude.extra["credential_ref"]["path"], "/home/u/.claude");
        assert_eq!(c.for_engine("codex-acp").unwrap().extra["provider"], "openai");
        assert!(claude.id.starts_with("cn_") && claude.id.len() == 15);
        let d2: Defaults = serde_json::from_str(&std::fs::read_to_string(cfg.join("defaults.json")).unwrap()).unwrap();
        assert_eq!(d2.coordinator().unwrap().model, "opus");
    }

    #[test]
    fn never_overwrites_existing_files_and_is_idempotent() {
        let d = tempfile::tempdir().unwrap();
        let cfg = d.path().join("config");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::write(cfg.join("routing.json"), "{\"mine\":true}").unwrap();
        let m = d.path().join("none.json");
        let w = SettingsService::seed_defaults(&cfg, &repo(), Path::new("/h"), &m, Some(std::ffi::OsStr::new(""))).unwrap();
        assert!(!w.contains(&"routing.json".to_string()));
        assert_eq!(std::fs::read_to_string(cfg.join("routing.json")).unwrap(), "{\"mine\":true}");
        assert!(SettingsService::seed_defaults(&cfg, &repo(), Path::new("/h"), &m, Some(std::ffi::OsStr::new(""))).unwrap().is_empty());
    }

    #[test]
    fn title_is_first_line_capped_at_80() {
        assert_eq!(title_of("\n  Fix the bug  \nmore"), "Fix the bug");
        assert_eq!(title_of(&"x".repeat(200)).chars().count(), 80);
    }

    use crate::testing::Fixture;
    use cortex_domain::testing::InMemoryStore;

    #[test]
    fn project_root_must_exist_and_be_a_directory() {
        let fx = Fixture::new();
        let svc = ProjectService::new(fx.store.clone());
        assert!(svc.create("x", Path::new("/definitely/not/here")).is_err());
        let file = fx.dir.path().join("f.txt");
        std::fs::write(&file, "x").unwrap();
        assert!(svc.create("x", &file).is_err());
        assert!(svc.create("  ", fx.dir.path()).is_err());
        let p = svc.create("Mine", fx.dir.path()).unwrap();
        assert_eq!(svc.list().unwrap().len(), 2);
        assert_eq!(svc.get(p.id()).unwrap().name(), "Mine");
    }

    #[test]
    fn create_and_start_moves_to_planning_with_a_short_title() {
        let fx = Fixture::new();
        let svc = TaskService::new(fx.store.clone());
        let at = svc.create_and_start(fx.project.id(), "  Fix login\nlong details").unwrap();
        let t = svc.get(&at).unwrap();
        assert_eq!((t.title(), t.state()), ("Fix login", TaskState::Planning));
        assert!(svc.create_and_start(&ProjectId::parse("p_none").unwrap(), "x").is_err());
        let events = EventLog::read(&*fx.store, &at).unwrap();
        assert!(matches!(events.last(), Some(DomainEvent::StateChanged { to: TaskState::Planning, .. })));
        assert_eq!(svc.list(fx.project.id()).unwrap().len(), 1);
    }

    #[test]
    fn message_to_an_active_task_is_queued_in_the_inbox() {
        let fx = Fixture::new();
        let svc = TaskService::new(fx.store.clone());
        let at = svc.create_and_start(fx.project.id(), "g").unwrap();
        assert!(svc.send_message(&at, "  ").is_err());
        assert_eq!(svc.send_message(&at, "also do y").unwrap(), SendOutcome::Queued);
        let inbox = EventLog::take_inbox(&*fx.store, &at).unwrap();
        assert_eq!((inbox.len(), inbox[0].text.as_str(), inbox[0].from.as_str()), (1, "also do y", "owner"));
        let v = svc.view(&at).unwrap();
        assert!(v.messages.iter().any(|m| m.role == "owner" && m.text == "also do y"));
    }

    #[test]
    fn message_to_a_finished_task_starts_a_new_revision() {
        let fx = Fixture::new();
        let svc = TaskService::new(fx.store.clone());
        let at = svc.create_and_start(fx.project.id(), "g").unwrap();
        svc.transition(&at, &mut |t| t.complete_with_answer("a")).unwrap();
        assert_eq!(svc.send_message(&at, "now more").unwrap(), SendOutcome::Restarted);
        let t = svc.get(&at).unwrap();
        assert_eq!((t.state(), t.revision(), t.answer()), (TaskState::Planning, 1, None));
        // cancelled tasks cannot continue
        svc.stop(&at).unwrap();
        assert!(svc.send_message(&at, "again").is_err());
    }

    #[test]
    fn message_while_waiting_answers_the_pending_question() {
        let fx = Fixture::new();
        let svc = TaskService::new(fx.store.clone());
        let at = svc.create_and_start(fx.project.id(), "g").unwrap();
        let (q, _) = Question::ask(QuestionSource::Coordinator, "which?", vec![], None).unwrap();
        QuestionRepo::create(&*fx.store, &at, &q).unwrap();
        svc.transition(&at, &mut |t| t.wait_for_user()).unwrap();
        let v = svc.view(&at).unwrap();
        assert_eq!(v.pending_question.as_ref().unwrap().text, "which?");
        assert_eq!(svc.send_message(&at, "this one").unwrap(), SendOutcome::Answered(q.id().clone()));
        let t = svc.get(&at).unwrap();
        assert_eq!(t.state(), TaskState::Planning, "resumed where it was");
        assert_eq!(QuestionRepo::get(&*fx.store, &at, q.id()).unwrap().unwrap().answer_text(), Some("this one"));
        let inbox = EventLog::take_inbox(&*fx.store, &at).unwrap();
        assert!(inbox.iter().any(|m| m.from == "answer" && m.text.contains("which?") && m.text.contains("this one")));
        assert!(svc.view(&at).unwrap().pending_question.is_none());
        assert!(svc.answer_question(&at, q.id(), "twice").is_err());
    }

    #[test]
    fn task_waits_until_every_question_is_answered() {
        let fx = Fixture::new();
        let svc = TaskService::new(fx.store.clone());
        let at = svc.create_and_start(fx.project.id(), "g").unwrap();
        let ask = |n: &str| {
            let (q, _) = Question::ask(QuestionSource::Node(NodeId::parse(n).unwrap()), "q?", vec![], None).unwrap();
            QuestionRepo::create(&*fx.store, &at, &q).unwrap();
            q
        };
        let (q1, q2) = (ask("n_a"), ask("n_b"));
        svc.transition(&at, &mut |t| t.wait_for_user()).unwrap();
        svc.answer_question(&at, q1.id(), "x").unwrap();
        assert_eq!(svc.get(&at).unwrap().state(), TaskState::WaitingUser);
        svc.answer_question(&at, q2.id(), "y").unwrap();
        assert_eq!(svc.get(&at).unwrap().state(), TaskState::Planning);
        assert!(EventLog::take_inbox(&*fx.store, &at).unwrap().is_empty(), "node answers go to the worker, not the coordinator");
    }

    #[test]
    fn stop_cancels_the_task() {
        let fx = Fixture::new();
        let svc = TaskService::new(fx.store.clone());
        let at = svc.create_and_start(fx.project.id(), "g").unwrap();
        svc.stop(&at).unwrap();
        assert_eq!(svc.get(&at).unwrap().state(), TaskState::Cancelled);
        assert!(svc.stop(&at).is_err());
    }

    #[test]
    fn coordinator_messages_merge_chunks() {
        let e = |k: &str, text: &str| json!({"at":"2026-01-01T00:00:00Z","kind":k,"update":{"sessionUpdate":"agent_message_chunk","content":{"text":text}}});
        let tool = json!({"at":"2026-01-01T00:00:01Z","kind":"update","update":{"sessionUpdate":"tool_call"}});
        let m = coordinator_messages(&[e("update", "Hel"), e("update", "lo"), tool, e("update", "Bye")]);
        assert_eq!(m.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(), vec!["Hello", "Bye"]);
    }

    #[test]
    fn settings_resolve_language_and_routes() {
        let fx = Fixture::new();
        let s = SettingsService::new(fx.store.clone());
        assert_eq!(s.language().unwrap(), "ru");
        let c = s.coordinator_route().unwrap();
        assert_eq!((c.engine(), c.model()), ("claude-agent-acp", "opus"));
        let node: PlanNode = serde_json::from_value(json!({"id":"a","role":"general","objective":"o","scope":["x"]})).unwrap();
        let (r1, reused) = s.node_route(&node, vec![], vec![], "g").unwrap();
        assert!(!reused);
        let (r2, _) = s.node_route(&node, vec![r1.clone()], vec![], "g").unwrap();
        assert_ne!((r1.engine(), r1.model()), (r2.engine(), r2.model()));
        let empty = SettingsService::new(Arc::new(InMemoryStore::new()));
        assert_eq!(empty.language().unwrap(), "en");
        assert!(empty.coordinator_route().is_err());
    }

    // ---- characterization tests: written after the services, pinning the behavior found by the coverage audit.

    #[test]
    fn characterizes_seed_never_touches_any_existing_file_and_leaves_no_temp_files() {
        let d = tempfile::tempdir().unwrap();
        let cfg = d.path().join("config");
        std::fs::create_dir_all(&cfg).unwrap();
        for f in ["connections.json", "defaults.json", "routing-profiles.json"] {
            std::fs::write(cfg.join(f), format!("{{\"mine\":\"{f}\"}}")).unwrap();
        }
        let w = SettingsService::seed_defaults(&cfg, &repo(), Path::new("/h"), &d.path().join("none.json"), Some(std::ffi::OsStr::new(""))).unwrap();
        let mut w2 = w.clone();
        w2.sort();
        assert_eq!(w2, ["auxiliary-models.json", "model-availability.json", "routing.json"], "only the missing files are written");
        for f in ["connections.json", "defaults.json", "routing-profiles.json"] {
            assert_eq!(std::fs::read_to_string(cfg.join(f)).unwrap(), format!("{{\"mine\":\"{f}\"}}"));
        }
        let leftovers: Vec<_> = std::fs::read_dir(&cfg).unwrap().filter_map(|e| e.ok()).filter(|e| e.file_name().to_string_lossy().ends_with(".tmp")).collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn characterizes_seeded_files_load_through_the_typed_settings_views() {
        let d = tempfile::tempdir().unwrap();
        let cfg = d.path().join("config");
        SettingsService::seed_defaults(&cfg, &repo(), Path::new("/h"), &d.path().join("none.json"), Some(std::ffi::OsStr::new(""))).unwrap();
        let read = |f: &str| std::fs::read_to_string(cfg.join(f)).unwrap();
        serde_json::from_str::<Routing>(&read("routing.json")).unwrap();
        serde_json::from_str::<RoutingProfiles>(&read("routing-profiles.json")).unwrap();
        serde_json::from_str::<Defaults>(&read("defaults.json")).unwrap();
        // without a manifest and without binaries on PATH the launch command is the bare engine name
        let c: Connections = serde_json::from_str(&read("connections.json")).unwrap();
        assert_eq!(c.for_engine("claude-agent-acp").unwrap().launch_command, vec!["claude-agent-acp"]);
        assert_eq!(c.for_engine("codex-acp").unwrap().launch_command, vec!["codex-acp"]);
    }

    #[test]
    fn characterizes_blank_goal_is_rejected_and_nothing_is_stored() {
        let fx = Fixture::new();
        let svc = TaskService::new(fx.store.clone());
        assert!(svc.create_and_start(fx.project.id(), "  \n ").is_err());
        assert!(svc.list(fx.project.id()).unwrap().is_empty());
    }

    #[test]
    fn characterizes_message_to_a_failed_task_starts_a_new_revision() {
        let fx = Fixture::new();
        let svc = TaskService::new(fx.store.clone());
        let at = svc.create_and_start(fx.project.id(), "g").unwrap();
        svc.transition(&at, &mut |t| t.fail("boom")).unwrap();
        assert_eq!(svc.send_message(&at, "try again").unwrap(), SendOutcome::Restarted);
        let t = svc.get(&at).unwrap();
        assert_eq!((t.state(), t.revision(), t.failure()), (TaskState::Planning, 1, None));
        let inbox = EventLog::take_inbox(&*fx.store, &at).unwrap();
        assert_eq!(inbox[0].text, "try again", "the follow-up reaches the coordinator through the inbox");
    }

    #[test]
    fn characterizes_message_to_a_cancelled_task_is_rejected_without_side_effects() {
        let fx = Fixture::new();
        let svc = TaskService::new(fx.store.clone());
        let at = svc.create_and_start(fx.project.id(), "g").unwrap();
        svc.stop(&at).unwrap();
        let events_before = EventLog::read(&*fx.store, &at).unwrap().len();
        assert!(svc.send_message(&at, "again").is_err());
        assert_eq!(svc.get(&at).unwrap().state(), TaskState::Cancelled);
        assert_eq!(EventLog::read(&*fx.store, &at).unwrap().len(), events_before, "nothing logged");
        assert!(EventLog::take_inbox(&*fx.store, &at).unwrap().is_empty(), "nothing queued");
    }

    #[test]
    fn characterizes_stop_is_rejected_for_a_completed_task() {
        let fx = Fixture::new();
        let svc = TaskService::new(fx.store.clone());
        let at = svc.create_and_start(fx.project.id(), "g").unwrap();
        svc.transition(&at, &mut |t| t.complete_with_answer("a")).unwrap();
        assert!(svc.stop(&at).is_err());
        assert_eq!(svc.get(&at).unwrap().state(), TaskState::Completed);
    }

    #[test]
    fn characterizes_blank_or_unknown_answers_are_rejected_and_the_question_stays_pending() {
        let fx = Fixture::new();
        let svc = TaskService::new(fx.store.clone());
        let at = svc.create_and_start(fx.project.id(), "g").unwrap();
        let (q, _) = Question::ask(QuestionSource::Coordinator, "which?", vec![], None).unwrap();
        QuestionRepo::create(&*fx.store, &at, &q).unwrap();
        svc.transition(&at, &mut |t| t.wait_for_user()).unwrap();
        assert!(svc.answer_question(&at, q.id(), "   ").is_err());
        assert!(svc.answer_question(&at, &QuestionId::parse("q_unknown").unwrap(), "x").is_err());
        assert_eq!(svc.get(&at).unwrap().state(), TaskState::WaitingUser);
        assert!(svc.view(&at).unwrap().pending_question.is_some());
        assert!(EventLog::take_inbox(&*fx.store, &at).unwrap().is_empty());
    }

    #[test]
    fn characterizes_answers_are_trimmed_and_forwarded_verbatim_to_the_coordinator() {
        let fx = Fixture::new();
        let svc = TaskService::new(fx.store.clone());
        let at = svc.create_and_start(fx.project.id(), "g").unwrap();
        let (q, _) = Question::ask(QuestionSource::Coordinator, "which?", vec![], None).unwrap();
        QuestionRepo::create(&*fx.store, &at, &q).unwrap();
        svc.transition(&at, &mut |t| t.wait_for_user()).unwrap();
        svc.answer_question(&at, q.id(), "  sqlite \n").unwrap();
        let stored = QuestionRepo::get(&*fx.store, &at, q.id()).unwrap().unwrap();
        assert_eq!(stored.answer_text(), Some("sqlite"));
        let inbox = EventLog::take_inbox(&*fx.store, &at).unwrap();
        assert_eq!(inbox[0].text, "Owner answer to your question \"which?\": sqlite");
    }

    #[test]
    fn characterizes_message_while_waiting_for_a_worker_question_answers_that_question() {
        let fx = Fixture::new();
        let svc = TaskService::new(fx.store.clone());
        let at = svc.create_and_start(fx.project.id(), "g").unwrap();
        let (q, _) = Question::ask(QuestionSource::Node(NodeId::parse("n_a").unwrap()), "port?", vec![], None).unwrap();
        QuestionRepo::create(&*fx.store, &at, &q).unwrap();
        svc.transition(&at, &mut |t| t.wait_for_user()).unwrap();
        assert_eq!(svc.send_message(&at, "8080").unwrap(), SendOutcome::Answered(q.id().clone()));
        assert!(EventLog::take_inbox(&*fx.store, &at).unwrap().is_empty(), "worker answers do not go to the coordinator inbox");
        assert!(EventLog::read(&*fx.store, &at).unwrap().iter().any(|e| matches!(e, DomainEvent::OwnerMessage { text, .. } if text == "8080")));
    }

    #[test]
    fn characterizes_project_root_is_canonicalized() {
        let fx = Fixture::new();
        let link = fx.dir.path().join("link");
        std::os::unix::fs::symlink(fx.dir.path(), &link).unwrap();
        let p = ProjectService::new(fx.store.clone()).create("via link", &link).unwrap();
        assert_eq!(p.root(), std::fs::canonicalize(fx.dir.path()).unwrap());
    }

    #[test]
    fn characterizes_view_maps_worker_results_verdicts_and_owner_messages() {
        let fx = Fixture::new();
        let svc = TaskService::new(fx.store.clone());
        let at = svc.create_and_start(fx.project.id(), "g").unwrap();
        svc.send_message(&at, "second thought").unwrap();
        let mut review = Node::review(0, 1, 0, "check".into(), vec!["a/".into()]).unwrap();
        review.start(Route::new("claude-agent-acp", "opus", Effort::Low).unwrap()).unwrap();
        review.complete(WorkerResult::from_value(&json!({"summary":"looks fine","report":"r","verdict":"APPROVE","findings":[]})).unwrap()).unwrap();
        NodeRepo::put(&*fx.store, &at, &review).unwrap();
        let v = svc.view(&at).unwrap();
        let w = &v.workers[0];
        assert_eq!((w.kind.as_str(), w.status.as_str(), w.verdict.as_deref(), w.summary.as_deref()), ("review", "completed", Some("APPROVE"), Some("looks fine")));
        assert_eq!(w.route.as_deref(), Some("claude-agent-acp/opus:low"));
        let owners: Vec<&str> = v.messages.iter().filter(|m| m.role == "owner").map(|m| m.text.as_str()).collect();
        assert_eq!(owners, ["g", "second thought"], "goal first, then follow-ups in order");
        assert_eq!((v.revision, v.state.as_str()), (0, "planning"));
    }

    #[test]
    fn characterizes_node_route_reports_when_avoided_routes_had_to_be_reused() {
        let fx = Fixture::new();
        let s = SettingsService::new(fx.store.clone());
        let node: PlanNode = serde_json::from_value(json!({"id":"a","role":"general","objective":"o","scope":["x"]})).unwrap();
        let mut avoid = vec![];
        let mut reused_at = None;
        for i in 0..30 {
            let (r, reused) = s.node_route(&node, avoid.clone(), vec![], "g").unwrap();
            if reused {
                reused_at = Some(i);
                break;
            }
            avoid.push(r);
        }
        assert!(reused_at.is_some_and(|i| i >= 2), "several distinct routes exist before one has to be reused: {reused_at:?}");
    }
}
