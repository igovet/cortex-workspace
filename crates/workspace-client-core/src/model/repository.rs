use super::{ProjectId, ReviewComment, TaskId};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectRepository {
    pub project_id: ProjectId,
    pub open_branch: String,
    pub default_branch: String,
    /// Credential-redacted display URL from the service, not a Git remote name.
    pub remote: String,
    pub branches: Vec<RepositoryBranch>,
    pub checkouts: Vec<RepositoryCheckout>,
    pub tree: Vec<String>,
    pub sources: BTreeMap<String, String>,
    pub task_diffs: Option<BTreeMap<TaskId, TaskDiff>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepositoryBranch {
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckoutKind {
    Main,
    Worktree,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepositoryCheckout {
    pub id: String,
    pub project_id: ProjectId,
    pub kind: CheckoutKind,
    pub branch: String,
    pub path: String,
    pub task_id: Option<TaskId>,
    pub label: Option<String>,
    pub base: String,
    pub upstream: Option<String>,
    pub ahead: u64,
    pub behind: u64,
    pub behind_of: BTreeMap<String, u64>,
    pub files: Vec<CheckoutFile>,
    pub sources: BTreeMap<String, String>,
    pub unavailable: Option<bool>,
    pub operation: Option<CheckoutOperation>,
    pub pull_handoff_available: Option<bool>,
    pub pull_resolution: Option<PullResolution>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutFile {
    #[serde(flatten)]
    pub diff: FileDiff,
    pub stage: FileStage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileStage {
    Staged,
    Unstaged,
    Untracked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutOperation {
    pub kind: String,
    pub conflicts: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullResolution {
    pub state: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskDiff {
    pub files: Vec<FileDiff>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskChangesSource {
    Recorded,
    Checkout,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskChanges {
    pub task_id: TaskId,
    pub source: Option<TaskChangesSource>,
    pub files: Option<Vec<FileDiff>>,
    pub unavailable_reason: Option<String>,
    pub comments: Option<Vec<ReviewComment>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectoryEntry {
    pub path: String,
    pub git: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectorySearch {
    pub query: String,
    pub home: String,
    pub entries: Vec<DirectoryEntry>,
    pub complete: bool,
    pub cancelled: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderOverview {
    pub entries: Vec<FolderOverviewEntry>,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderOverviewEntry {
    pub path: String,
    pub dir: bool,
    pub ignored: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderListing {
    pub overview: Option<FolderOverview>,
    pub folders: Vec<FolderRead>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FolderRead {
    Listed {
        dir: String,
        entries: Vec<FolderEntry>,
        more: u64,
        exact: bool,
    },
    Refused {
        dir: String,
        code: String,
        message: String,
    },
}

impl FolderRead {
    pub fn path(&self) -> &str {
        match self {
            Self::Listed { dir, .. } | Self::Refused { dir, .. } => dir,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportTitle {
    pub report_id: String,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderEntry {
    pub name: String,
    pub dir: bool,
    pub ignored: Option<bool>,
    pub link: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileDiff {
    pub path: String,
    pub status: String,
    pub add: u64,
    pub del: u64,
    pub hunks: Vec<DiffHunk>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffHunk {
    pub header: String,
    pub lines: Vec<DiffLine>,
    pub staged: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub old: Option<u64>,
    pub new: Option<u64>,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffLineKind {
    Ctx,
    Add,
    Del,
}
