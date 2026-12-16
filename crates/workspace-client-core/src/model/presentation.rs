use super::{AttachmentInput, ExecutionId};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Number;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictState {
    None,
    Conflict,
    Resolving,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessState {
    Live,
    Stopped,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkState {
    Unmerged,
    Merged,
    DiscardConfirmed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClosedAs {
    AsIs,
    Cancel,
    External,
    Unconfirmed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntegrationMethod {
    Squash,
    Pr,
    Commit,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Integration {
    pub method: IntegrationMethod,
    pub target_branch: String,
    pub digest: Option<String>,
    pub automatic: Option<bool>,
    /// False means the accepted result was already in the target; None is an older record.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub committed: Option<bool>,
    pub url: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RetentionAnchor {
    At(i64),
    NoAutomaticCleanup,
}

// A legacy archive omits retentionAt; explicit null disables automatic cleanup.
fn retention_anchor<'de, D: Deserializer<'de>>(d: D) -> Result<Option<RetentionAnchor>, D::Error> {
    Ok(Some(match Option::<i64>::deserialize(d)? {
        Some(at) => RetentionAnchor::At(at),
        None => RetentionAnchor::NoAutomaticCleanup,
    }))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveRecord {
    pub at: i64,
    pub previous_status: Option<String>,
    pub unfinished: Option<bool>,
    pub stop_unconfirmed: Option<bool>,
    #[serde(
        default,
        deserialize_with = "retention_anchor",
        skip_serializing_if = "Option::is_none"
    )]
    pub retention_at: Option<RetentionAnchor>,
    pub size_mb: Option<Number>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConflictFile {
    pub path: String,
    pub blocks: Vec<ConflictBlock>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConflictBlock {
    pub id: String,
    pub choice: Option<String>,
    // The conflict renderer owns the side, result and highlighting shapes.
    #[serde(flatten)]
    pub presentation: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergeConflict {
    pub conflict_id: Option<String>,
    pub git_state: Option<String>,
    pub handoff: Option<MergeHandoff>,
    pub fresh_checks: Option<FreshChecks>,
    pub finished: Option<bool>,
    pub files: Option<Vec<ConflictFile>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergeHandoff {
    pub state: String,
    pub request_id: Option<String>,
    pub execution_id: Option<ExecutionId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FreshChecks {
    pub state: String,
    pub revision: Option<String>,
    pub request_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewComment {
    pub id: String,
    pub path: String,
    pub line: u64,
    pub text: String,
    pub sent: bool,
    pub attachments: Option<Vec<AttachmentInput>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskSpend {
    pub retry_not_before: Option<i64>,
}

/// Product fields shared by the saved board and hydrated reads. Missing data is
/// not a stopped process, a clean workspace or a verified close.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskPresentation {
    /// The draft's saved command has not yet been materialized as a task.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub draft_pending: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conflict: Option<ConflictState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge: Option<MergeConflict>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub process: Option<ProcessState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spend: Option<TaskSpend>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub work: Option<WorkState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub integration: Option<Integration>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archive: Option<ArchiveRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closed_as: Option<ClosedAs>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub done_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_verified_by_cortex: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unexpected_changes: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub purge_blocker: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkout_branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rework_available: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_rework_available: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rework_version: Option<String>,
    // Both explicitly null is the service-confirmed no-execution binding.
    // Missing keys are not interchangeable with that binding.
    #[serde(
        default,
        deserialize_with = "present_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub rework_owner_epoch: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "present_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub rework_execution_id: Option<Option<ExecutionId>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rework_event: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archive_hold: Option<String>,
}

fn present_option<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(d).map(Some)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldActor {
    Runtime,
    Agent,
    Owner,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewUnblockAction {
    Wait,
    RequestChanges,
    RerunChecks,
    Refresh,
}
