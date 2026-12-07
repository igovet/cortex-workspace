use super::{
    Acceptance, Checkout, ExecutionId, HoldActor, PendingResult, ProjectId, ResultRecord,
    ReviewComment, ReviewUnblockAction, SprintId, TaskId, TaskPresentation, TaskProjection,
    Version,
};
use serde::{Deserialize, Serialize};

/// Product status is distinct from the Core lifecycle's `TaskState`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Draft,
    Working,
    NeedsYou,
    Stopping,
    Paused,
    Review,
    ReadyToMerge,
    Done,
    ClosedUnverified,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessMode {
    Development,
    Guarded,
    Auto,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    Auto,
    En,
    Ru,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskSettings {
    pub model: String,
    pub effort: String,
    pub mode: AccessMode,
    pub language: Language,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewFacts {
    pub accept: bool,
    pub reason: Option<String>,
    pub pending: Option<bool>,
    pub acknowledge_open_checks: Option<bool>,
    pub unblock_action: Option<ReviewUnblockAction>,
    pub workspace_changed: Option<bool>,
    pub next_actor: Option<HoldActor>,
    pub owner_actions: Option<Vec<String>>,
    pub asks: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitFacts {
    pub target_branch: String,
    pub already_in_target: bool,
    pub same_branch: Option<bool>,
    pub commit_available: Option<bool>,
    pub no_changes: Option<bool>,
    pub pending: Option<bool>,
    pub refreshing: Option<bool>,
    pub reason: Option<String>,
}

/// Thin board row. Missing saved description, settings, or checkout do not
/// imply an empty description, default settings, or the main checkout.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Task {
    pub id: TaskId,
    pub project_id: ProjectId,
    pub sprint_id: Option<SprintId>,
    pub planning_sprint_id: Option<SprintId>,
    pub execution_id: Option<ExecutionId>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub description_preview: Option<String>,
    pub status: Option<TaskStatus>,
    pub source_version: Option<Version>,
    pub checkout: Option<Checkout>,
    pub target_branch: Option<String>,
    pub dependencies: Option<Vec<TaskId>>,
    pub settings: Option<TaskSettings>,
    pub projection: Option<TaskProjection>,
    #[serde(flatten)]
    pub presentation: TaskPresentation,
}

/// Hydrated facts for a task; the scoped read identity travels separately.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskOverlay {
    pub task_id: TaskId,
    pub execution_id: Option<ExecutionId>,
    pub checkout: Option<Checkout>,
    pub target_branch: Option<String>,
    pub status: Option<TaskStatus>,
    pub result: Option<ResultRecord>,
    pub acceptance: Option<Acceptance>,
    pub review: Option<ReviewFacts>,
    pub git: Option<GitFacts>,
    pub pending_result: Option<PendingResult>,
    pub comments: Option<Vec<ReviewComment>>,
    /// From the task-scoped workers read, not an inventory of checkout files.
    pub recorded_edit_paths: Option<std::collections::BTreeSet<String>>,
    #[serde(flatten)]
    pub presentation: TaskPresentation,
}
