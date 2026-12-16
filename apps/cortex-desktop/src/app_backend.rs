//! `Backend` over the real application layer (`cortex_app::App`).
//!
//! The mapping functions are pure (application DTO -> UI view model) and unit-tested.
//! The backend itself only translates ids/errors and delegates; no business rules.

use crate::strings::role_label;
use crate::view_model::*;
use cortex_app::view as dto;
use cortex_app::{App, AppError};
use cortex_domain::{Project, ProjectId, QuestionId, Task, TaskId, TaskRef};
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

pub fn map_state(s: &str) -> TaskState {
    match s {
        "planning" => TaskState::Planning,
        "executing" => TaskState::Executing,
        "reviewing" => TaskState::Reviewing,
        "verifying" => TaskState::Verifying,
        "reconciling" => TaskState::Reconciling,
        "waiting_user" => TaskState::WaitingUser,
        "completed" => TaskState::Completed,
        "failed" => TaskState::Failed,
        "cancelled" => TaskState::Cancelled,
        "paused" => TaskState::Paused,
        _ => TaskState::Draft,
    }
}

pub fn map_node_status(s: &str) -> NodeStatus {
    match s {
        "running" => NodeStatus::Running,
        "completed" => NodeStatus::Completed,
        "failed" => NodeStatus::Failed,
        _ => NodeStatus::Pending,
    }
}

/// `engine/model:effort` -> `engine/model effort`.
pub fn map_route(route: &str) -> String {
    match route.rsplit_once(':') {
        Some((head, effort)) => format!("{head} {effort}"),
        None => route.to_string(),
    }
}

pub fn map_worker(w: &dto::WorkerView) -> WorkerView {
    let body = w
        .summary
        .clone()
        .or_else(|| w.error.clone())
        .or_else(|| (!w.activity.trim().is_empty()).then(|| w.activity.clone()));
    let summary = match (&w.verdict, body) {
        (Some(v), Some(b)) => Some(format!("Вердикт: {v}. {b}")),
        (Some(v), None) => Some(format!("Вердикт: {v}")),
        (None, b) => b,
    };
    WorkerView {
        id: w.node_id.clone(),
        role: w.role.clone(),
        objective: w.objective.clone(),
        status: map_node_status(&w.status),
        route: w.route.as_deref().map(map_route),
        summary,
    }
}

/// Plan nodes come from the accepted plan JSON; their status from the matching execution worker.
pub fn map_plan(plan: &Value, workers: &[dto::WorkerView]) -> Option<PlanView> {
    let tasks = plan.get("tasks")?.as_array()?;
    let nodes = tasks
        .iter()
        .filter_map(|t| {
            let id = t.get("id")?.as_str()?.to_string();
            let status = workers
                .iter()
                .find(|w| w.plan_id == id && w.kind == "execution")
                .map(|w| map_node_status(&w.status))
                .unwrap_or(NodeStatus::Pending);
            Some(PlanNodeView {
                role: t.get("role").and_then(Value::as_str).unwrap_or("").to_string(),
                objective: t.get("objective").and_then(Value::as_str).unwrap_or("").to_string(),
                id,
                status,
            })
        })
        .collect::<Vec<_>>();
    (!nodes.is_empty()).then_some(PlanView { nodes })
}

fn map_check_outcome(o: &str) -> CheckStatus {
    match o {
        "passed" => CheckStatus::Passed,
        "failed" => CheckStatus::Failed,
        _ => CheckStatus::Skipped,
    }
}

fn map_question(q: &dto::QuestionView, workers: &[dto::WorkerView]) -> QuestionView {
    let from = if q.from == "coordinator" {
        "Координатор".to_string()
    } else {
        workers.iter().find(|w| w.node_id == q.from).map(|w| role_label(&w.role)).unwrap_or_else(|| q.from.clone())
    };
    QuestionView { id: q.id.clone(), from, text: q.text.clone(), options: q.options.clone() }
}

fn map_result(v: &dto::TaskView) -> Option<ResultView> {
    let text = v.synthesis.as_ref().map(|s| s.text.clone()).or_else(|| v.answer.clone());
    let mut checks: Vec<CheckView> =
        v.verification.iter().map(|c| CheckView { name: c.name.clone(), status: map_check_outcome(&c.outcome) }).collect();
    if let Some(s) = &v.synthesis {
        checks.extend(s.not_verified.iter().map(|(item, blocker)| CheckView { name: format!("{item}: {blocker}"), status: CheckStatus::Skipped }));
    }
    if text.is_none() && checks.is_empty() {
        return None;
    }
    Some(ResultView { text: text.filter(|t| !t.trim().is_empty()).unwrap_or_else(|| "Итог не сформирован".into()), checks })
}

pub fn map_task_view(v: &dto::TaskView) -> TaskView {
    let state = map_state(&v.state);
    let mut feed: Vec<FeedItem> = v
        .messages
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let id = format!("m{i}");
            if m.role == "owner" {
                FeedItem::Owner { id, text: m.text.clone() }
            } else {
                FeedItem::Coordinator { id, text: m.text.clone() }
            }
        })
        .collect();
    feed.extend(v.workers.iter().map(|w| FeedItem::Worker(map_worker(w))));
    match state {
        TaskState::Failed => {
            // Raw core reason; the presenter turns it into Russian.
            feed.push(FeedItem::Failure { id: "failure".into(), text: v.failure.clone().unwrap_or_default() });
        }
        TaskState::Cancelled => feed.push(FeedItem::Note { id: "cancelled".into(), text: "Задача остановлена".into() }),
        _ => {}
    }
    TaskView {
        id: v.id.clone(),
        title: v.title.clone(),
        state,
        feed,
        plan: v.plan.as_ref().and_then(|p| map_plan(p, &v.workers)),
        question: v.pending_question.as_ref().map(|q| map_question(q, &v.workers)),
        result: map_result(v),
    }
}

pub fn map_project(p: &Project) -> ProjectItem {
    ProjectItem { id: p.id().to_string(), name: p.name().to_string(), root: p.root().to_string_lossy().into_owned() }
}

pub fn map_task_item(t: &Task) -> TaskItem {
    TaskItem {
        id: t.id().to_string(),
        project_id: t.project_id().to_string(),
        title: t.title().to_string(),
        state: map_state(t.state().as_str()),
        updated_at: t.updated_at().timestamp(),
    }
}

pub fn sort_newest_first(mut tasks: Vec<TaskItem>) -> Vec<TaskItem> {
    tasks.sort_by_key(|t| std::cmp::Reverse(t.updated_at));
    tasks
}

fn err(e: AppError) -> BackendError {
    BackendError(e.to_string())
}

fn bad_id(e: impl std::fmt::Display) -> BackendError {
    BackendError(e.to_string())
}

/// UI backend over the application facade.
pub struct AppBackend {
    app: App,
    /// task id -> project id (the UI addresses tasks by id only).
    owners: Mutex<HashMap<String, String>>,
}

impl AppBackend {
    pub fn new(app: App) -> Self {
        Self { app, owners: Mutex::new(HashMap::new()) }
    }

    fn remember(&self, tasks: &[TaskItem]) {
        let mut o = self.owners.lock().unwrap();
        for t in tasks {
            o.insert(t.id.clone(), t.project_id.clone());
        }
    }

    fn task_ref(&self, task: &str) -> BackendResult<TaskRef> {
        let known = self.owners.lock().unwrap().get(task).cloned();
        let project = match known {
            Some(p) => p,
            None => {
                for p in self.list_projects()? {
                    self.list_tasks(&p.id)?;
                }
                self.owners.lock().unwrap().get(task).cloned().ok_or_else(|| BackendError(format!("задача {task} не найдена")))?
            }
        };
        Ok(TaskRef::new(ProjectId::parse(project).map_err(bad_id)?, TaskId::parse(task).map_err(bad_id)?))
    }
}

impl Backend for AppBackend {
    fn list_projects(&self) -> BackendResult<Vec<ProjectItem>> {
        Ok(self.app.list_projects().map_err(err)?.iter().map(map_project).collect())
    }

    fn create_project(&self, name: &str, root: &str) -> BackendResult<ProjectItem> {
        self.app.create_project(name, Path::new(root.trim())).map(|p| map_project(&p)).map_err(err)
    }

    fn list_tasks(&self, project: &str) -> BackendResult<Vec<TaskItem>> {
        let id = ProjectId::parse(project).map_err(bad_id)?;
        let items: Vec<TaskItem> = self.app.list_tasks(&id).map_err(err)?.iter().map(map_task_item).collect();
        self.remember(&items);
        Ok(sort_newest_first(items))
    }

    fn create_task(&self, project: &str, goal: &str) -> BackendResult<crate::view_model::TaskId> {
        let id = ProjectId::parse(project).map_err(bad_id)?;
        let at = self.app.create_task(&id, goal).map_err(err)?;
        self.owners.lock().unwrap().insert(at.task.to_string(), at.project.to_string());
        Ok(at.task.to_string())
    }

    fn task_view(&self, task: &str) -> BackendResult<TaskView> {
        let at = self.task_ref(task)?;
        self.app.task_view(&at).map(|v| map_task_view(&v)).map_err(err)
    }

    fn send_message(&self, task: &str, text: &str) -> BackendResult<()> {
        let at = self.task_ref(task)?;
        self.app.send_message(&at, text).map(|_| ()).map_err(err)
    }

    fn answer_question(&self, task: &str, qid: &str, answer: &str) -> BackendResult<()> {
        let at = self.task_ref(task)?;
        let q = QuestionId::parse(qid).map_err(bad_id)?;
        self.app.answer_question(&at, &q, answer).map_err(err)
    }

    fn stop_task(&self, task: &str) -> BackendResult<()> {
        let at = self.task_ref(task)?;
        self.app.stop_task(&at).map_err(err)
    }

    fn subscribe(&self, notify: Box<dyn Fn() + Send + Sync>) {
        self.app.subscribe(notify);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortex_app::view as dto;
    use serde_json::json;

    fn base() -> dto::TaskView {
        dto::TaskView {
            id: "t_1".into(),
            project_id: "p_1".into(),
            title: "Заголовок".into(),
            goal: "Цель".into(),
            state: "executing".into(),
            revision: 0,
            failure: None,
            messages: vec![],
            workers: vec![],
            plan: None,
            pending_question: None,
            questions: vec![],
            answer: None,
            synthesis: None,
            verification: vec![],
        }
    }

    fn worker(plan_id: &str, status: &str) -> dto::WorkerView {
        dto::WorkerView {
            node_id: format!("n_{plan_id}"),
            plan_id: plan_id.into(),
            kind: "execution".into(),
            role: "general".into(),
            objective: "obj".into(),
            status: status.into(),
            route: Some("claude/sonnet:high".into()),
            summary: None,
            error: None,
            attempts: 1,
            dependencies: vec![],
            verdict: None,
            activity: String::new(),
        }
    }

    #[test]
    fn every_task_state_maps() {
        let all = [
            ("draft", TaskState::Draft),
            ("planning", TaskState::Planning),
            ("executing", TaskState::Executing),
            ("reviewing", TaskState::Reviewing),
            ("verifying", TaskState::Verifying),
            ("reconciling", TaskState::Reconciling),
            ("waiting_user", TaskState::WaitingUser),
            ("completed", TaskState::Completed),
            ("failed", TaskState::Failed),
            ("cancelled", TaskState::Cancelled),
            ("paused", TaskState::Paused),
        ];
        for (s, st) in all {
            assert_eq!(map_state(s), st, "{s}");
        }
        assert_eq!(map_state("???"), TaskState::Draft);
    }

    #[test]
    fn route_is_engine_model_space_effort() {
        assert_eq!(map_route("claude/sonnet:high"), "claude/sonnet high");
        assert_eq!(map_route("codex/gpt-5"), "codex/gpt-5");
    }

    #[test]
    fn node_status_maps() {
        assert_eq!(map_node_status("pending"), NodeStatus::Pending);
        assert_eq!(map_node_status("running"), NodeStatus::Running);
        assert_eq!(map_node_status("completed"), NodeStatus::Completed);
        assert_eq!(map_node_status("failed"), NodeStatus::Failed);
        assert_eq!(map_node_status("weird"), NodeStatus::Pending);
    }

    #[test]
    fn messages_are_chronological_owner_and_coordinator() {
        let mut v = base();
        v.messages = vec![
            dto::ChatMessage { role: "owner".into(), text: "цель".into(), at: "1".into() },
            dto::ChatMessage { role: "coordinator".into(), text: "план".into(), at: "2".into() },
            dto::ChatMessage { role: "owner".into(), text: "ещё".into(), at: "3".into() },
        ];
        let t = map_task_view(&v);
        assert_eq!(t.title, "Заголовок");
        assert_eq!(t.state, TaskState::Executing);
        assert!(matches!(&t.feed[0], FeedItem::Owner { text, .. } if text == "цель"));
        assert!(matches!(&t.feed[1], FeedItem::Coordinator { text, .. } if text == "план"));
        assert!(matches!(&t.feed[2], FeedItem::Owner { text, .. } if text == "ещё"));
        let ids: std::collections::HashSet<_> = t.feed.iter().map(feed_id).collect();
        assert_eq!(ids.len(), 3, "ids unique");
    }

    fn feed_id(f: &FeedItem) -> String {
        match f {
            FeedItem::Owner { id, .. } | FeedItem::Coordinator { id, .. } | FeedItem::Note { id, .. } | FeedItem::Failure { id, .. } => id.clone(),
            FeedItem::Worker(w) => w.id.clone(),
        }
    }

    #[test]
    fn worker_maps_route_status_and_detail() {
        let mut w = worker("a", "completed");
        w.summary = Some("готово".into());
        w.verdict = Some("approve".into());
        let m = map_worker(&w);
        assert_eq!(m.id, "n_a");
        assert_eq!(m.status, NodeStatus::Completed);
        assert_eq!(m.route.as_deref(), Some("claude/sonnet high"));
        assert_eq!(m.summary.as_deref(), Some("Вердикт: approve. готово"));

        let mut f = worker("b", "failed");
        f.error = Some("engine died".into());
        assert_eq!(map_worker(&f).summary.as_deref(), Some("engine died"));

        let mut r = worker("c", "running");
        r.route = None;
        r.activity = "работаю…".into();
        let m = map_worker(&r);
        assert_eq!(m.route, None);
        assert_eq!(m.summary.as_deref(), Some("работаю…"));
        assert_eq!(map_worker(&worker("d", "pending")).summary, None);
    }

    #[test]
    fn workers_follow_messages_in_feed() {
        let mut v = base();
        v.messages = vec![dto::ChatMessage { role: "owner".into(), text: "g".into(), at: "1".into() }];
        v.workers = vec![worker("a", "running")];
        let t = map_task_view(&v);
        assert!(matches!(t.feed.last().unwrap(), FeedItem::Worker(w) if w.id == "n_a"));
    }

    #[test]
    fn plan_nodes_take_status_from_their_workers() {
        let mut v = base();
        v.plan = Some(json!({"tasks":[
            {"id":"a","role":"explorer","objective":"искать"},
            {"id":"b","role":"general","objective":"делать"}
        ]}));
        v.workers = vec![worker("a", "completed")];
        let plan = map_task_view(&v).plan.unwrap();
        assert_eq!(plan.nodes.len(), 2);
        assert_eq!(plan.nodes[0].id, "a");
        assert_eq!(plan.nodes[0].role, "explorer");
        assert_eq!(plan.nodes[0].status, NodeStatus::Completed);
        assert_eq!(plan.nodes[1].status, NodeStatus::Pending);
        assert_eq!(map_plan(&json!({}), &[]), None);
    }

    #[test]
    fn pending_question_maps_asker() {
        let mut v = base();
        v.workers = vec![worker("a", "running")];
        v.pending_question = Some(dto::QuestionView {
            id: "q_1".into(),
            from: "coordinator".into(),
            text: "?".into(),
            options: vec!["да".into()],
            recommended: None,
            answer: None,
        });
        let q = map_task_view(&v).question.unwrap();
        assert_eq!((q.id.as_str(), q.from.as_str(), q.options.len()), ("q_1", "Координатор", 1));
        let mut v2 = v.clone();
        v2.pending_question.as_mut().unwrap().from = "n_a".into();
        assert_eq!(map_task_view(&v2).question.unwrap().from, "Исполнитель");
        v2.pending_question.as_mut().unwrap().from = "n_zzz".into();
        assert_eq!(map_task_view(&v2).question.unwrap().from, "n_zzz");
    }

    #[test]
    fn result_uses_synthesis_or_answer_and_verification_checks() {
        let mut v = base();
        assert!(map_task_view(&v).result.is_none());
        v.answer = Some("42".into());
        assert_eq!(map_task_view(&v).result.unwrap().text, "42");
        v.synthesis = Some(dto::SynthesisView {
            text: "итог".into(),
            outcomes: vec![],
            not_verified: vec![("e2e".into(), "нет стенда".into())],
        });
        v.verification = vec![
            dto::CheckView { name: "cargo test".into(), outcome: "passed".into(), command: None, blocker: None },
            dto::CheckView { name: "clippy".into(), outcome: "failed".into(), command: None, blocker: None },
            dto::CheckView { name: "fmt".into(), outcome: "not_run".into(), command: None, blocker: Some("нет".into()) },
            dto::CheckView { name: "lint".into(), outcome: "unverified".into(), command: None, blocker: None },
        ];
        let r = map_task_view(&v).result.unwrap();
        assert_eq!(r.text, "итог");
        let st: Vec<_> = r.checks.iter().map(|c| (c.name.as_str(), c.status)).collect();
        assert_eq!(
            st,
            vec![
                ("cargo test", CheckStatus::Passed),
                ("clippy", CheckStatus::Failed),
                ("fmt", CheckStatus::Skipped),
                ("lint", CheckStatus::Skipped),
                ("e2e: нет стенда", CheckStatus::Skipped),
            ]
        );
    }

    #[test]
    fn failure_and_cancellation_become_notes() {
        let mut v = base();
        v.state = "failed".into();
        v.failure = Some("не удалось запустить движок".into());
        let t = map_task_view(&v);
        assert!(matches!(t.feed.last().unwrap(), FeedItem::Failure { text, .. } if text == "не удалось запустить движок"));
        v.state = "cancelled".into();
        v.failure = None;
        assert!(matches!(map_task_view(&v).feed.last().unwrap(), FeedItem::Note { text, .. } if text == "Задача остановлена"));
    }

    #[test]
    fn project_and_task_items_map_from_domain() {
        use cortex_domain::{Project, Task, TaskOptions};
        let p = Project::create("Имя", "/tmp").unwrap();
        let pi = map_project(&p);
        assert_eq!((pi.name.as_str(), pi.root.as_str()), ("Имя", "/tmp"));
        assert_eq!(pi.id, p.id().to_string());
        let (t, _) = Task::create(p.id().clone(), "Название", "цель", TaskOptions::default()).unwrap();
        let ti = map_task_item(&t);
        assert_eq!((ti.id.as_str(), ti.title.as_str()), (t.id().as_str(), "Название"));
        assert_eq!(ti.project_id, p.id().to_string());
        assert_eq!(ti.state, TaskState::Draft);
    }

    #[test]
    fn tasks_are_sorted_newest_first() {
        let mk = |id: &str, at| TaskItem { id: id.into(), project_id: "p".into(), title: id.into(), state: TaskState::Draft, updated_at: at };
        let sorted = sort_newest_first(vec![mk("a", 1), mk("b", 3), mk("c", 2)]);
        assert_eq!(sorted.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec!["b", "c", "a"]);
    }
}
