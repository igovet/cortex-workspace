use super::{
    ExecutionId, ExecutionKey, HistoryId, QuestionId, ResultRecord, TaskKey, Version, WorkerId,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskSession {
    pub execution: ExecutionKey,
    pub rows: Vec<ConversationRow>,
    pub workers: Vec<Worker>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<TaskPlan>,
    pub decisions: Vec<Decision>,
}

/// Display facts installed with the execution's roster, independent of message history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskPlan {
    #[serde(default)]
    pub revision: u64,
    pub version: Option<u64>,
    pub done: Option<usize>,
    pub total: Option<usize>,
    #[serde(default)]
    pub nodes: Vec<PlanStep>,
    #[serde(default)]
    pub history: Vec<PlanChange>,
    #[serde(rename = "historyCursor")]
    pub history_cursor: Option<u64>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub results: std::collections::BTreeMap<String, PlanResult>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanResult {
    pub report_id: Option<String>,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanChange {
    pub reason: String,
    pub removed: Vec<String>,
    pub added: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanStep {
    pub id: String,
    pub title: String,
    pub who: String,
    pub role_label: Option<String>,
    pub worker_id: Option<WorkerId>,
    pub completed: Option<bool>,
    pub report_id: Option<String>,
    pub reason: Option<String>,
    #[serde(default)]
    pub repair_of: Vec<String>,
    #[serde(default)]
    pub scope: Vec<String>,
    #[serde(default)]
    pub dependencies: Vec<String>,
}

/// A normalized display row, not the native `HistoryRow` envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationRow {
    pub key: ConversationKey,
    pub revision: Option<Version>,
    pub kind: String,
    pub text: Option<String>,
    pub recorded_at: Option<String>,
    /// The worker attempt this runtime row records (the history row's `workerDispatch`):
    /// the feed's evidence that a worker ran, as opposed to the session's roster.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<WorkerAttempt>,
}

/// One recorded worker dispatch: which worker, which of its attempts, and how it ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerAttempt {
    pub worker_id: WorkerId,
    pub attempt_id: String,
    pub role_label: Option<String>,
    /// `completed`, `failed` or `interrupted` once the attempt ended.
    pub terminal_status: Option<String>,
    /// A later row that only updates the original dispatch; it adds no feed entry.
    #[serde(default)]
    pub update_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "by", content = "id", rename_all = "snake_case")]
pub enum ConversationKey {
    History(HistoryId),
    /// Use only when the sequence is unique in both scoped reads.
    LegacySequence(Version),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Worker {
    pub id: WorkerId,
    pub runtime_attempt_id: Option<String>,
    pub role: String,
    pub role_label: Option<String>,
    pub status: WorkerStatus,
    pub goal: String,
    pub now: Option<String>,
    pub waits_for: Option<String>,
    pub result: Option<ResultRecord>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerStatus {
    Working,
    WaitingYou,
    Pending,
    NotStarted,
    Paused,
    Completed,
    Failed,
    Cancelled,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Decision {
    Question(Question),
    Permission(Permission),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Question {
    pub id: QuestionId,
    pub from: String,
    pub worker_id: Option<WorkerId>,
    pub text: String,
    pub description: Option<String>,
    pub options: Vec<QuestionOption>,
    pub answer: Option<QuestionAnswer>,
    pub withdrawn: bool,
    pub suspended: Option<bool>,
    pub at: Option<i64>,
    pub held: Option<bool>,
    pub options_only: Option<bool>,
    pub batch_id: Option<String>,
    pub topic: Option<String>,
    pub replaced_by: Option<QuestionId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuestionOption {
    pub label: String,
    pub sub: Option<String>,
    pub option_id: Option<String>,
    pub recommended: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuestionAnswer {
    pub text: String,
    pub at: Option<i64>,
    pub attachments: Option<Vec<AttachmentReference>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentReference {
    pub name: String,
    pub mime_type: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InlineAttachment {
    pub name: String,
    pub mime_type: String,
    pub data: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AttachmentInput {
    Reference(AttachmentReference),
    Inline(InlineAttachment),
    Name(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Permission {
    pub id: String,
    pub text: String,
    pub operation: Option<String>,
    pub paths: Option<Vec<String>>,
    pub withdrawn: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DraftVersion(pub u64);

/// Exact scope and version used to acknowledge local text after a receipt.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftTicket {
    pub task: TaskKey,
    pub execution_id: Option<ExecutionId>,
    pub question_id: Option<QuestionId>,
    pub requirement_revision: Option<String>,
    pub binding: Option<super::DraftBinding>,
    pub version: DraftVersion,
}
