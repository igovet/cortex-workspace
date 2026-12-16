//! Off-UI-thread execution of `Backend` calls.
//!
//! The UI thread never calls the backend: it sends a [`Command`] to a dedicated worker
//! thread, which runs it and sends a [`Reply`] back (then pokes the UI thread through a
//! `wake` callback so it can drain replies). Everything here is plain Rust and unit-tested
//! with fake backends; `ui_bridge` applies the replies to the window.

use crate::view_model::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;

/// What the UI currently shows; decides what a refresh reads.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RefreshReq {
    pub project: Option<ProjectId>,
    /// Task whose page is open.
    pub task: Option<TaskId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub req: RefreshReq,
    pub projects: Vec<ProjectItem>,
    /// The project actually shown: `req.project` if it exists, otherwise the first one.
    pub project: Option<ProjectId>,
    pub tasks: Vec<TaskItem>,
    /// Present only when `req.task` was requested for the resolved project.
    pub task: Option<BackendResult<TaskView>>,
    /// Failures of the list calls (shown in the banner).
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Refresh(RefreshReq),
    CreateProject { name: String, root: String },
    CreateTask { project: ProjectId, goal: String },
    SendMessage { task: TaskId, text: String },
    Answer { task: TaskId, qid: String, answer: String },
    Stop { task: TaskId },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    SendMessage,
    Answer,
    Stop,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    Refreshed(Box<Snapshot>),
    ProjectCreated(BackendResult<ProjectItem>),
    TaskCreated(BackendResult<TaskId>),
    Done(Action, BackendResult<()>),
    /// Result of the folder picker (empty = cancelled). Produced by the UI side, not the worker.
    FolderPicked(String),
}

pub fn load_snapshot(backend: &dyn Backend, req: &RefreshReq) -> Snapshot {
    let mut errors = vec![];
    let projects = backend.list_projects().unwrap_or_else(|e| {
        errors.push(format!("Не удалось загрузить проекты: {e}"));
        vec![]
    });
    let project = req
        .project
        .as_ref()
        .filter(|id| projects.iter().any(|p| &p.id == *id))
        .cloned()
        .or_else(|| projects.first().map(|p| p.id.clone()));
    let tasks = match &project {
        Some(p) => backend.list_tasks(p).unwrap_or_else(|e| {
            errors.push(format!("Не удалось загрузить задачи: {e}"));
            vec![]
        }),
        None => vec![],
    };
    let task = match (&req.task, &project) {
        (Some(t), Some(p)) if req.project.as_ref() == Some(p) => Some(backend.task_view(t)),
        _ => None,
    };
    Snapshot { req: req.clone(), projects, project, tasks, task, errors }
}

pub fn execute(backend: &dyn Backend, cmd: Command) -> Reply {
    match cmd {
        Command::Refresh(req) => Reply::Refreshed(Box::new(load_snapshot(backend, &req))),
        Command::CreateProject { name, root } => Reply::ProjectCreated(backend.create_project(&name, &root)),
        Command::CreateTask { project, goal } => Reply::TaskCreated(backend.create_task(&project, &goal)),
        Command::SendMessage { task, text } => Reply::Done(Action::SendMessage, backend.send_message(&task, &text)),
        Command::Answer { task, qid, answer } => Reply::Done(Action::Answer, backend.answer_question(&task, &qid, &answer)),
        Command::Stop { task } => Reply::Done(Action::Stop, backend.stop_task(&task)),
    }
}

/// Dedicated thread running backend commands in submission order.
pub struct Worker {
    cmds: Option<Sender<Command>>,
    join: Option<JoinHandle<()>>,
}

impl Worker {
    /// `wake` is called (from the worker thread) after every reply is queued.
    pub fn spawn(backend: Arc<dyn Backend>, replies: Sender<Reply>, wake: Arc<dyn Fn() + Send + Sync>) -> Worker {
        let (tx, rx) = mpsc::channel::<Command>();
        let join = std::thread::Builder::new()
            .name("backend-worker".into())
            .spawn(move || {
                while let Ok(cmd) = rx.recv() {
                    let reply = execute(&*backend, cmd);
                    if replies.send(reply).is_err() {
                        break;
                    }
                    wake();
                }
            })
            .expect("spawn backend worker");
        Worker { cmds: Some(tx), join: Some(join) }
    }

    pub fn submit(&self, cmd: Command) {
        if let Some(tx) = &self.cmds {
            let _ = tx.send(cmd);
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // Close the channel; do not join: a slow backend call must not block closing the window.
        self.cmds.take();
        self.join.take();
    }
}

pub fn reply_channel() -> (Sender<Reply>, Receiver<Reply>) {
    mpsc::channel()
}

/// Collapses bursts of notifications into one pending wake-up.
#[derive(Default)]
pub struct Coalescer {
    pending: AtomicBool,
}

impl Coalescer {
    /// True when the caller should schedule a wake-up (none is pending yet).
    pub fn try_begin(&self) -> bool {
        !self.pending.swap(true, Ordering::AcqRel)
    }
    /// Called when the wake-up runs: later notifications schedule a new one.
    pub fn finish(&self) {
        self.pending.store(false, Ordering::Release);
    }
}

/// Test doubles shared by unit and integration tests.
pub mod testing {
    use super::*;
    use std::time::Duration;

    /// Delegates to `inner`, sleeping `delay` in every call and counting them.
    pub struct SlowBackend<B> {
        pub inner: B,
        pub delay: Duration,
        pub calls: std::sync::atomic::AtomicUsize,
        pub threads: std::sync::Mutex<Vec<std::thread::ThreadId>>,
    }

    impl<B> SlowBackend<B> {
        pub fn new(inner: B, delay: Duration) -> Self {
            Self { inner, delay, calls: Default::default(), threads: Default::default() }
        }
        fn pause(&self) {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.threads.lock().unwrap().push(std::thread::current().id());
            std::thread::sleep(self.delay);
        }
    }

    impl<B: Backend> Backend for SlowBackend<B> {
        fn list_projects(&self) -> BackendResult<Vec<ProjectItem>> {
            self.pause();
            self.inner.list_projects()
        }
        fn create_project(&self, name: &str, root: &str) -> BackendResult<ProjectItem> {
            self.pause();
            self.inner.create_project(name, root)
        }
        fn list_tasks(&self, project: &str) -> BackendResult<Vec<TaskItem>> {
            self.pause();
            self.inner.list_tasks(project)
        }
        fn create_task(&self, project: &str, goal: &str) -> BackendResult<TaskId> {
            self.pause();
            self.inner.create_task(project, goal)
        }
        fn task_view(&self, task: &str) -> BackendResult<TaskView> {
            self.pause();
            self.inner.task_view(task)
        }
        fn send_message(&self, task: &str, text: &str) -> BackendResult<()> {
            self.pause();
            self.inner.send_message(task, text)
        }
        fn answer_question(&self, task: &str, qid: &str, answer: &str) -> BackendResult<()> {
            self.pause();
            self.inner.answer_question(task, qid, answer)
        }
        fn stop_task(&self, task: &str) -> BackendResult<()> {
            self.pause();
            self.inner.stop_task(task)
        }
        fn subscribe(&self, notify: Box<dyn Fn() + Send + Sync>) {
            self.inner.subscribe(notify)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::SlowBackend;
    use super::*;
    use crate::fake_backend::FakeBackend;
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    #[test]
    fn snapshot_resolves_first_project_and_loads_its_tasks() {
        let b = FakeBackend::demo_static();
        let s = load_snapshot(&b, &RefreshReq::default());
        assert!(!s.projects.is_empty());
        assert_eq!(s.project.as_deref(), Some(s.projects[0].id.as_str()));
        assert_eq!(s.tasks.len(), 3);
        assert!(s.task.is_none() && s.errors.is_empty());
    }

    #[test]
    fn snapshot_loads_open_task_only_for_the_requested_project() {
        let b = FakeBackend::demo_static();
        let p = b.list_projects().unwrap()[0].id.clone();
        let ok = load_snapshot(&b, &RefreshReq { project: Some(p.clone()), task: Some("t_1".into()) });
        assert_eq!(ok.task.unwrap().unwrap().id, "t_1");
        let gone = load_snapshot(&b, &RefreshReq { project: Some("missing".into()), task: Some("t_1".into()) });
        assert_eq!(gone.project.as_deref(), Some(p.as_str()), "falls back to the first project");
        assert!(gone.task.is_none(), "task of a vanished project is not loaded");
        let bad = load_snapshot(&b, &RefreshReq { project: Some(p), task: Some("nope".into()) });
        assert!(bad.task.unwrap().is_err());
    }

    struct Broken;
    impl Backend for Broken {
        fn list_projects(&self) -> BackendResult<Vec<ProjectItem>> {
            Err(BackendError("диск недоступен".into()))
        }
        fn create_project(&self, _: &str, _: &str) -> BackendResult<ProjectItem> {
            Err(BackendError("нет папки".into()))
        }
        fn list_tasks(&self, _: &str) -> BackendResult<Vec<TaskItem>> {
            Err(BackendError("x".into()))
        }
        fn create_task(&self, _: &str, _: &str) -> BackendResult<TaskId> {
            Err(BackendError("x".into()))
        }
        fn task_view(&self, _: &str) -> BackendResult<TaskView> {
            Err(BackendError("x".into()))
        }
        fn send_message(&self, _: &str, _: &str) -> BackendResult<()> {
            Err(BackendError("не отправлено".into()))
        }
        fn answer_question(&self, _: &str, _: &str, _: &str) -> BackendResult<()> {
            Err(BackendError("x".into()))
        }
        fn stop_task(&self, _: &str) -> BackendResult<()> {
            Err(BackendError("x".into()))
        }
        fn subscribe(&self, _: Box<dyn Fn() + Send + Sync>) {}
    }

    #[test]
    fn list_failures_are_reported_not_swallowed() {
        let s = load_snapshot(&Broken, &RefreshReq::default());
        assert!(s.projects.is_empty() && s.project.is_none());
        assert_eq!(s.errors.len(), 1);
        assert!(s.errors[0].contains("диск недоступен"));
    }

    #[test]
    fn execute_maps_every_command_and_propagates_errors() {
        assert_eq!(
            execute(&Broken, Command::SendMessage { task: "t".into(), text: "x".into() }),
            Reply::Done(Action::SendMessage, Err(BackendError("не отправлено".into())))
        );
        assert!(matches!(execute(&Broken, Command::CreateProject { name: "n".into(), root: "r".into() }), Reply::ProjectCreated(Err(_))));
        let b = FakeBackend::demo_static();
        assert!(matches!(execute(&b, Command::Stop { task: "t_1".into() }), Reply::Done(Action::Stop, Ok(()))));
    }

    #[test]
    fn worker_runs_commands_off_the_calling_thread_in_order() {
        let backend = Arc::new(SlowBackend::new(FakeBackend::demo_static(), Duration::from_millis(60)));
        let (tx, rx) = reply_channel();
        let wakes = Arc::new(AtomicUsize::new(0));
        let w = wakes.clone();
        let worker = Worker::spawn(backend.clone(), tx, Arc::new(move || {
            w.fetch_add(1, Ordering::SeqCst);
        }));
        let started = Instant::now();
        worker.submit(Command::Refresh(RefreshReq::default()));
        worker.submit(Command::Stop { task: "t_1".into() });
        assert!(started.elapsed() < Duration::from_millis(40), "submit does not block");
        assert!(matches!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), Reply::Refreshed(_)));
        assert!(matches!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), Reply::Done(Action::Stop, Ok(()))));
        assert_eq!(wakes.load(Ordering::SeqCst), 2);
        let me = std::thread::current().id();
        assert!(backend.threads.lock().unwrap().iter().all(|t| *t != me));
    }

    #[test]
    fn coalescer_schedules_one_wakeup_per_burst() {
        let c = Coalescer::default();
        assert!(c.try_begin());
        assert!(!c.try_begin());
        assert!(!c.try_begin());
        c.finish();
        assert!(c.try_begin());
    }
}
