//! UI-facing view model and the `Backend` boundary.
//!
//! Everything here is plain Rust: no Slint types. The UI renders these structs
//! (see `ui_bridge`), and the real application layer will implement `Backend` later;
//! `fake_backend::FakeBackend` is the in-memory implementation used for now.

use std::fmt;

pub type ProjectId = String;
pub type TaskId = String;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectItem {
    pub id: ProjectId,
    pub name: String,
    pub root: String,
}

/// Mirror of the domain task state machine (kept UI-local so the UI has no domain dependency).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskState {
    Draft,
    Planning,
    Executing,
    Reviewing,
    Verifying,
    Reconciling,
    WaitingUser,
    Completed,
    Failed,
    Cancelled,
    Paused,
}

impl TaskState {
    /// The task is being worked on, so "stop" makes sense.
    pub fn is_active(self) -> bool {
        matches!(
            self,
            TaskState::Planning
                | TaskState::Executing
                | TaskState::Reviewing
                | TaskState::Verifying
                | TaskState::Reconciling
                | TaskState::WaitingUser
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskItem {
    pub id: TaskId,
    pub project_id: ProjectId,
    pub title: String,
    pub state: TaskState,
    /// Unix seconds.
    pub updated_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeStatus {
    Pending,
    Running,
    Completed,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerView {
    pub id: String,
    pub role: String,
    pub objective: String,
    pub status: NodeStatus,
    /// `engine/model effort`, once routed.
    pub route: Option<String>,
    pub summary: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedItem {
    /// Owner (user) message; the first one is the task goal.
    Owner { id: String, text: String },
    /// Coordinator message; may contain ``` fenced code blocks.
    Coordinator { id: String, text: String },
    Worker(WorkerView),
    /// Small system note ("Задача остановлена").
    Note { id: String, text: String },
    /// Why the task failed; rendered as a danger-colored note.
    Failure { id: String, text: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanNodeView {
    pub id: String,
    pub role: String,
    pub objective: String,
    pub status: NodeStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PlanView {
    pub nodes: Vec<PlanNodeView>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuestionView {
    pub id: String,
    /// Who asks: "Координатор" or a worker role.
    pub from: String,
    pub text: String,
    pub options: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckStatus {
    Passed,
    Failed,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckView {
    pub name: String,
    pub status: CheckStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResultView {
    /// Synthesis or answer text.
    pub text: String,
    pub checks: Vec<CheckView>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskView {
    pub id: TaskId,
    pub title: String,
    pub state: TaskState,
    pub feed: Vec<FeedItem>,
    pub plan: Option<PlanView>,
    pub question: Option<QuestionView>,
    pub result: Option<ResultView>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendError(pub String);

impl fmt::Display for BackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BackendError {}

pub type BackendResult<T> = Result<T, BackendError>;

/// Boundary between the UI and the application layer.
///
/// Calls may be made from the UI thread, so implementations should return quickly.
/// `subscribe` registers a callback invoked (from any thread) whenever anything
/// visible changed; the UI then re-reads what it shows.
pub trait Backend: Send + Sync {
    fn list_projects(&self) -> BackendResult<Vec<ProjectItem>>;
    fn create_project(&self, name: &str, root: &str) -> BackendResult<ProjectItem>;
    fn list_tasks(&self, project: &str) -> BackendResult<Vec<TaskItem>>;
    /// Creates and starts a task; returns its id.
    fn create_task(&self, project: &str, goal: &str) -> BackendResult<TaskId>;
    fn task_view(&self, task: &str) -> BackendResult<TaskView>;
    fn send_message(&self, task: &str, text: &str) -> BackendResult<()>;
    fn answer_question(&self, task: &str, qid: &str, answer: &str) -> BackendResult<()>;
    fn stop_task(&self, task: &str) -> BackendResult<()>;
    fn subscribe(&self, notify: Box<dyn Fn() + Send + Sync>);
}
