//! In-memory `Backend` with seeded demo data. Used until the real application layer is wired.

use crate::view_model::*;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex,
};
use std::thread;
use std::time::Duration;

type Listener = Box<dyn Fn() + Send + Sync>;

struct State {
    projects: Vec<ProjectItem>,
    tasks: Vec<TaskView>,
    task_meta: Vec<(TaskId, ProjectId, i64)>,
}

struct Inner {
    state: Mutex<State>,
    listeners: Mutex<Vec<Listener>>,
    seq: AtomicU64,
    /// Simulated agent activity on background threads (off in unit tests).
    scripted: bool,
}

#[derive(Clone)]
pub struct FakeBackend {
    inner: Arc<Inner>,
}

pub fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

impl FakeBackend {
    /// Demo data, with simulated agent activity.
    pub fn demo() -> Self {
        Self::build(true, true)
    }

    /// Demo data, no background threads: fully deterministic.
    pub fn demo_static() -> Self {
        Self::build(true, false)
    }

    /// No projects: shows the empty state.
    pub fn empty() -> Self {
        Self::build(false, false)
    }

    fn build(seed: bool, scripted: bool) -> Self {
        let inner = Inner {
            state: Mutex::new(State { projects: vec![], tasks: vec![], task_meta: vec![] }),
            listeners: Mutex::new(vec![]),
            seq: AtomicU64::new(100),
            scripted,
        };
        let me = Self { inner: Arc::new(inner) };
        if seed {
            me.seed();
        }
        me
    }

    fn next_id(&self, prefix: &str) -> String {
        format!("{prefix}_{}", self.inner.seq.fetch_add(1, Ordering::SeqCst))
    }

    fn notify(inner: &Inner) {
        for l in inner.listeners.lock().unwrap().iter() {
            l();
        }
    }

    fn seed(&self) {
        let now = now_secs();
        let mut st = self.inner.state.lock().unwrap();
        st.projects.push(ProjectItem {
            id: "p_1".into(),
            name: "Cortex Workspace".into(),
            root: "/home/user/projects/cortex-workspace".into(),
        });
        st.projects.push(ProjectItem {
            id: "p_2".into(),
            name: "Сайт документации".into(),
            root: "/home/user/projects/docs-site".into(),
        });
        let w = |id: &str, role: &str, obj: &str, status, route: Option<&str>, sum: Option<&str>| {
            WorkerView {
                id: id.into(),
                role: role.into(),
                objective: obj.into(),
                status,
                route: route.map(Into::into),
                summary: sum.map(Into::into),
            }
        };
        let pn = |id: &str, role: &str, obj: &str, status| PlanNodeView {
            id: id.into(),
            role: role.into(),
            objective: obj.into(),
            status,
        };

        // Task 1: waiting for the owner's answer (question + plan + workers).
        let plan1 = PlanView {
            nodes: vec![
                pn("n_explore", "explorer", "Изучить текущую схему сессий и найти точки входа авторизации", NodeStatus::Completed),
                pn("n_impl", "general", "Добавить проверку токена в middleware и тесты", NodeStatus::Running),
                pn("n_docs", "general", "Обновить раздел документации про авторизацию", NodeStatus::Pending),
            ],
        };
        st.tasks.push(TaskView {
            id: "t_1".into(),
            title: "Добавить авторизацию по токену".into(),
            state: TaskState::WaitingUser,
            feed: vec![
                FeedItem::Owner { id: "m1".into(), text: "Добавь в API авторизацию по bearer-токену: проверка в middleware, тесты и описание в документации.".into() },
                FeedItem::Coordinator { id: "m2".into(), text: "Разберу структуру проекта и составлю план. Сначала нужно понять, как сейчас устроены сессии.".into() },
                FeedItem::Worker(w("w1", "explorer", "Изучить текущую схему сессий и найти точки входа авторизации", NodeStatus::Completed, Some("claude/haiku low"),
                    Some("Сессии хранятся в `src/session.rs`; точка входа для middleware - `api::router()`. Токены нигде не проверяются."))),
                FeedItem::Worker(w("w2", "general", "Добавить проверку токена в middleware и тесты", NodeStatus::Running, Some("codex/gpt-5 medium"), None)),
                FeedItem::Coordinator { id: "m3".into(), text: "Исполнитель готов к проверке токена, но нужно решение по формату хранения.\n\nПример заголовка:\n```\nAuthorization: Bearer <token>\n```\nКакой вариант выбираем?".into() },
            ],
            plan: Some(plan1),
            question: Some(QuestionView {
                id: "q_1".into(),
                from: "Координатор".into(),
                text: "Где хранить список разрешённых токенов?".into(),
                options: vec!["В конфиге".into(), "В файле tokens.json".into(), "В переменных окружения".into()],
            }),
            result: None,
        });
        st.task_meta.push(("t_1".into(), "p_1".into(), now - 120));

        // Task 2: completed with result and checks.
        st.tasks.push(TaskView {
            id: "t_2".into(),
            title: "Рефакторинг модуля маршрутизации".into(),
            state: TaskState::Completed,
            feed: vec![
                FeedItem::Owner { id: "m1".into(), text: "Упрости модуль маршрутизации: убери дублирование выбора модели и добавь тесты.".into() },
                FeedItem::Coordinator { id: "m2".into(), text: "План готов: два исполнителя работают параллельно, затем проверка сборки.".into() },
                FeedItem::Worker(w("w1", "general", "Вынести выбор модели в одну функцию", NodeStatus::Completed, Some("claude/sonnet medium"),
                    Some("Выбор модели вынесен в `resolve_route`, дубли удалены. Изменены 3 файла."))),
                FeedItem::Worker(w("w2", "general", "Покрыть маршрутизацию тестами", NodeStatus::Completed, Some("codex/gpt-5 medium"),
                    Some("Добавлено 12 тестов, все проходят."))),
                FeedItem::Worker(w("w3", "build_verification", "Запустить сборку и тесты", NodeStatus::Completed, Some("claude/haiku low"),
                    Some("`cargo test` без ошибок."))),
                FeedItem::Coordinator { id: "m3".into(), text: "Работа завершена. Основное изменение:\n```rust\nfn resolve_route(req: &Request) -> Route {\n    candidates(req).next().unwrap_or_default()\n}\n```\nОстальные модули используют эту функцию.".into() },
            ],
            plan: Some(PlanView { nodes: vec![
                pn("n_a", "general", "Вынести выбор модели в одну функцию", NodeStatus::Completed),
                pn("n_b", "general", "Покрыть маршрутизацию тестами", NodeStatus::Completed),
                pn("n_c", "build_verification", "Запустить сборку и тесты", NodeStatus::Completed),
            ] }),
            question: None,
            result: Some(ResultView {
                text: "Маршрутизация упрощена: единая функция resolve_route, 12 новых тестов, сборка зелёная.".into(),
                checks: vec![
                    CheckView { name: "cargo test --workspace".into(), status: CheckStatus::Passed },
                    CheckView { name: "cargo clippy -- -D warnings".into(), status: CheckStatus::Passed },
                    CheckView { name: "cargo fmt --check".into(), status: CheckStatus::Skipped },
                ],
            }),
        });
        st.task_meta.push(("t_2".into(), "p_1".into(), now - 3 * 3600));

        // Task 3: failed.
        st.tasks.push(TaskView {
            id: "t_3".into(),
            title: "Миграция форматов настроек из устаревших конфигурационных файлов в новую схему версии 2".into(),
            state: TaskState::Failed,
            feed: vec![
                FeedItem::Owner { id: "m1".into(), text: "Перенеси настройки в новый формат.".into() },
                FeedItem::Coordinator { id: "m2".into(), text: "Не удалось получить доступ к исходным настройкам.".into() },
                FeedItem::Note { id: "n1".into(), text: "node n_a: no alternative route; reusing an avoided one".into() },
                FeedItem::Failure { id: "f1".into(), text: "no usable coordinator route".into() },
            ],
            plan: None,
            question: None,
            result: None,
        });
        st.task_meta.push(("t_3".into(), "p_1".into(), now - 2 * 86_400));
    }

    fn touch(st: &mut State, task: &str) {
        if let Some(m) = st.task_meta.iter_mut().find(|m| m.0 == task) {
            m.2 = now_secs();
        }
    }

    fn with_task<R>(
        inner: &Inner,
        task: &str,
        f: impl FnOnce(&mut TaskView) -> R,
    ) -> BackendResult<R> {
        let mut st = inner.state.lock().unwrap();
        let r = {
            let t = st
                .tasks
                .iter_mut()
                .find(|t| t.id == task)
                .ok_or_else(|| BackendError(format!("задача не найдена: {task}")))?;
            f(t)
        };
        Self::touch(&mut st, task);
        Ok(r)
    }

    /// Simulated coordinator/worker activity after a task is started or messaged.
    fn simulate(&self, task: String, kind: Sim) {
        if !self.inner.scripted {
            return;
        }
        let inner = self.inner.clone();
        thread::spawn(move || {
            let step = |ms: u64, f: &dyn Fn(&mut TaskView)| {
                thread::sleep(Duration::from_millis(ms));
                // A stopped task stays stopped.
                let _ = FakeBackend::with_task(&inner, &task, |t| {
                    if t.state != TaskState::Cancelled {
                        f(t)
                    }
                });
                FakeBackend::notify(&inner);
            };
            match kind {
                Sim::Start => {
                    step(900, &|t| {
                        t.feed.push(FeedItem::Coordinator { id: "c1".into(), text: "Изучаю задачу и составляю план.".into() });
                    });
                    step(1500, &|t| {
                        t.state = TaskState::Executing;
                        t.plan = Some(PlanView { nodes: vec![PlanNodeView {
                            id: "n_1".into(), role: "general".into(),
                            objective: "Выполнить задачу".into(), status: NodeStatus::Running }] });
                        t.feed.push(FeedItem::Worker(WorkerView {
                            id: "w_1".into(), role: "general".into(), objective: "Выполнить задачу".into(),
                            status: NodeStatus::Running, route: Some("claude/sonnet medium".into()), summary: None }));
                    });
                    step(2500, &|t| {
                        t.state = TaskState::Completed;
                        if let Some(p) = &mut t.plan { p.nodes[0].status = NodeStatus::Completed; }
                        for f in &mut t.feed {
                            if let FeedItem::Worker(w) = f {
                                w.status = NodeStatus::Completed;
                                w.summary = Some("Задача выполнена.".into());
                            }
                        }
                        t.result = Some(ResultView { text: "Задача выполнена (демо-результат).".into(),
                            checks: vec![CheckView { name: "cargo test".into(), status: CheckStatus::Passed }] });
                    });
                }
                Sim::Reply(text) => {
                    step(900, &|t| {
                        t.state = TaskState::Completed;
                        t.feed.push(FeedItem::Coordinator { id: format!("c{}", t.feed.len()), text: format!("Принято: «{text}». Учту это в дальнейшей работе.") });
                    });
                }
                Sim::Answered => {
                    step(1200, &|t| {
                        t.state = TaskState::Completed;
                        t.feed.push(FeedItem::Coordinator { id: format!("c{}", t.feed.len()), text: "Спасибо, продолжаю с выбранным вариантом.".into() });
                    });
                }
            }
        });
    }
}

enum Sim {
    Start,
    Reply(String),
    Answered,
}

impl Backend for FakeBackend {
    fn list_projects(&self) -> BackendResult<Vec<ProjectItem>> {
        Ok(self.inner.state.lock().unwrap().projects.clone())
    }

    fn create_project(&self, name: &str, root: &str) -> BackendResult<ProjectItem> {
        let (name, root) = (name.trim(), root.trim());
        if name.is_empty() {
            return Err(BackendError("Укажите название проекта".into()));
        }
        if root.is_empty() {
            return Err(BackendError("Укажите папку проекта".into()));
        }
        let item = ProjectItem { id: self.next_id("p"), name: name.into(), root: root.into() };
        self.inner.state.lock().unwrap().projects.push(item.clone());
        Self::notify(&self.inner);
        Ok(item)
    }

    fn list_tasks(&self, project: &str) -> BackendResult<Vec<TaskItem>> {
        let st = self.inner.state.lock().unwrap();
        let mut items: Vec<TaskItem> = st
            .task_meta
            .iter()
            .filter(|m| m.1 == project)
            .filter_map(|m| {
                st.tasks.iter().find(|t| t.id == m.0).map(|t| TaskItem {
                    id: t.id.clone(),
                    project_id: m.1.clone(),
                    title: t.title.clone(),
                    state: t.state,
                    updated_at: m.2,
                })
            })
            .collect();
        items.sort_by_key(|t| std::cmp::Reverse(t.updated_at));
        Ok(items)
    }

    fn create_task(&self, project: &str, goal: &str) -> BackendResult<TaskId> {
        let goal = goal.trim();
        if goal.is_empty() {
            return Err(BackendError("Опишите задачу".into()));
        }
        let id = self.next_id("t");
        {
            let mut st = self.inner.state.lock().unwrap();
            if !st.projects.iter().any(|p| p.id == project) {
                return Err(BackendError(format!("проект не найден: {project}")));
            }
            let title: String = goal.lines().next().unwrap_or(goal).chars().take(70).collect();
            st.tasks.push(TaskView {
                id: id.clone(),
                title,
                state: TaskState::Planning,
                feed: vec![FeedItem::Owner { id: "m1".into(), text: goal.into() }],
                plan: None,
                question: None,
                result: None,
            });
            st.task_meta.push((id.clone(), project.into(), now_secs()));
        }
        Self::notify(&self.inner);
        self.simulate(id.clone(), Sim::Start);
        Ok(id)
    }

    fn task_view(&self, task: &str) -> BackendResult<TaskView> {
        let st = self.inner.state.lock().unwrap();
        st.tasks
            .iter()
            .find(|t| t.id == task)
            .cloned()
            .ok_or_else(|| BackendError(format!("задача не найдена: {task}")))
    }

    fn send_message(&self, task: &str, text: &str) -> BackendResult<()> {
        let text = text.trim().to_string();
        if text.is_empty() {
            return Ok(());
        }
        Self::with_task(&self.inner, task, |t| {
            t.feed.push(FeedItem::Owner { id: format!("o{}", t.feed.len()), text: text.clone() });
            t.state = TaskState::Planning;
            t.result = None;
        })?;
        Self::notify(&self.inner);
        self.simulate(task.into(), Sim::Reply(text));
        Ok(())
    }

    fn answer_question(&self, task: &str, qid: &str, answer: &str) -> BackendResult<()> {
        Self::with_task(&self.inner, task, |t| {
            if t.question.as_ref().map(|q| q.id.as_str()) != Some(qid) {
                return Err(BackendError("вопрос уже закрыт".into()));
            }
            t.question = None;
            t.feed.push(FeedItem::Owner { id: format!("o{}", t.feed.len()), text: answer.into() });
            t.state = TaskState::Executing;
            Ok(())
        })??;
        Self::notify(&self.inner);
        self.simulate(task.into(), Sim::Answered);
        Ok(())
    }

    fn stop_task(&self, task: &str) -> BackendResult<()> {
        Self::with_task(&self.inner, task, |t| {
            if t.state.is_active() {
                t.state = TaskState::Cancelled;
                t.question = None;
                t.feed.push(FeedItem::Note { id: format!("n{}", t.feed.len()), text: "Задача остановлена".into() });
            }
        })?;
        Self::notify(&self.inner);
        Ok(())
    }

    fn subscribe(&self, notify: Box<dyn Fn() + Send + Sync>) {
        self.inner.listeners.lock().unwrap().push(notify);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seeded_demo_has_three_tasks_in_different_states() {
        let b = FakeBackend::demo_static();
        let tasks = b.list_tasks("p_1").unwrap();
        assert_eq!(tasks.len(), 3);
        let states: Vec<_> = tasks.iter().map(|t| t.state).collect();
        assert!(states.contains(&TaskState::WaitingUser));
        assert!(states.contains(&TaskState::Completed));
        assert!(states.contains(&TaskState::Failed));
    }

    #[test]
    fn create_project_validates_and_notifies() {
        let b = FakeBackend::empty();
        let hits = Arc::new(AtomicU64::new(0));
        let h = hits.clone();
        b.subscribe(Box::new(move || {
            h.fetch_add(1, Ordering::SeqCst);
        }));
        assert!(b.create_project("", "/x").is_err());
        let p = b.create_project(" Demo ", "/tmp/demo").unwrap();
        assert_eq!(p.name, "Demo");
        assert_eq!(b.list_projects().unwrap().len(), 1);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn answer_question_clears_it_and_stop_cancels() {
        let b = FakeBackend::demo_static();
        assert!(b.answer_question("t_1", "wrong", "x").is_err());
        b.answer_question("t_1", "q_1", "В конфиге").unwrap();
        let v = b.task_view("t_1").unwrap();
        assert!(v.question.is_none());
        assert_eq!(v.state, TaskState::Executing);
        b.stop_task("t_1").unwrap();
        assert_eq!(b.task_view("t_1").unwrap().state, TaskState::Cancelled);
    }

    #[test]
    fn create_task_and_message() {
        let b = FakeBackend::demo_static();
        let id = b.create_task("p_1", "Сделай что-нибудь\nподробнее").unwrap();
        let v = b.task_view(&id).unwrap();
        assert_eq!(v.title, "Сделай что-нибудь");
        assert_eq!(v.state, TaskState::Planning);
        b.send_message(&id, "ещё").unwrap();
        assert_eq!(b.task_view(&id).unwrap().feed.len(), 2);
        assert!(b.create_task("nope", "x").is_err());
    }
}
