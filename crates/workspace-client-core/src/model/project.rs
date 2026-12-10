use super::{MachineId, ProjectId, ProjectRepository, ReadState, Sprint, Task, TaskOverlay};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Project {
    pub id: ProjectId,
    pub machine_id: MachineId,
    pub name: String,
    pub repository: String,
    pub open_branch: Option<String>,
    pub default_branch: Option<String>,
    pub activated: Option<bool>,
    pub issue: Option<String>,
    pub issue_cause: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectStatus {
    pub ready: bool,
    pub state: String,
    pub reason: Option<String>,
    pub message: Option<String>,
}

impl ProjectStatus {
    /// Whether this is a project issue rather than a normal startup or recovery.
    /// Status words are rendered separately; a missing reason is not synthesized.
    pub fn has_issue(&self) -> bool {
        !self.ready
            && (self
                .message
                .as_ref()
                .is_some_and(|message| !message.is_empty())
                || self
                    .reason
                    .as_ref()
                    .is_some_and(|reason| !reason.is_empty())
                || !matches!(self.state.as_str(), "starting" | "recovering"))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectSlice {
    pub project: Project,
    pub tasks: Vec<Task>,
    pub sprints: Vec<Sprint>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectFacts {
    pub repository: ReadState<RepositorySnapshot>,
    pub tasks: Vec<TaskOverlay>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepositorySnapshot {
    pub has_git: bool,
    pub branch: Option<String>,
    pub detached: Option<bool>,
    pub dirty: Option<bool>,
    pub ahead: Option<u64>,
    pub behind: Option<u64>,
    pub details: Option<ProjectRepository>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum Checkout {
    Main {
        branch: String,
    },
    Worktree {
        branch: String,
        path: String,
        id: Option<String>,
        unavailable: Option<bool>,
        cleanup_retry_ready: Option<bool>,
        existing_branch: Option<String>,
    },
}
