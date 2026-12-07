use super::{
    AttachmentInput, CheckoutKind, HoldActor, ProjectId, SessionOptions, SprintId, TaskId,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SprintRunMode {
    Manual,
    Hybrid,
    Automatic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SprintPlanning {
    Planning,
    Question,
    Ready,
    Created,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueState {
    Idle,
    Running,
    Paused,
    Complete,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Sprint {
    pub id: SprintId,
    pub project_id: ProjectId,
    pub title: Option<String>,
    pub description: String,
    pub run_mode: SprintRunMode,
    pub planning: SprintPlanning,
    pub planning_task_id: Option<TaskId>,
    /// None means this older or partial read did not include the conversation.
    pub conversation: Option<Vec<SprintEntry>>,
    pub checkout: Option<SprintCheckout>,
    pub target_branch: Option<String>,
    pub task_ids: Vec<TaskId>,
    pub plan: Option<SprintPlan>,
    pub materialized_version: Option<u64>,
    pub history: Option<Vec<SprintPlan>>,
    pub queue_state: QueueState,
    pub pause_reason: Option<String>,
    pub automatic_queue: Option<SprintQueue>,
    pub settings: Option<SessionOptions>,
    pub archived_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SprintEntry {
    pub kind: SprintEntryKind,
    pub text: String,
    pub options: Option<Vec<String>>,
    pub at: Option<i64>,
    pub attachments: Option<Vec<AttachmentInput>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SprintEntryKind {
    Question,
    Answer,
    Note,
    Message,
    Event,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SprintCheckout {
    pub kind: CheckoutKind,
    pub shared: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SprintPlan {
    pub version: u64,
    pub items: Vec<PlanItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanItem {
    pub key: String,
    pub title: Option<String>,
    pub description: String,
    pub depends_on: Vec<String>,
    pub acceptance: Option<String>,
    pub complexity: Option<PlanComplexity>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanComplexity {
    Low,
    Normal,
    High,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SprintQueue {
    pub kind: QueueHoldKind,
    pub task_id: Option<TaskId>,
    pub code: String,
    pub reason: String,
    pub needs_owner: bool,
    pub hold_id: Option<String>,
    pub next_actor: Option<HoldActor>,
    pub owner_actions: Option<Vec<String>>,
    pub asks: Option<Vec<String>>,
    pub allowed_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueHoldKind {
    StartRefused,
    Continuation,
    SettlementBlocked,
    OwnerIntegration,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveSprintGraph {
    pub contract_version: u32,
    pub sprint_id: SprintId,
    pub graph_revision: String,
    pub complete: bool,
    pub members: Vec<LiveSprintMember>,
    pub priority: Vec<TaskId>,
    pub order: SprintOrder,
    pub revisions: Option<Vec<SprintRevision>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveSprintMember {
    pub task_id: TaskId,
    pub read_status: LiveMemberRead,
    /// None means unread dependencies; Some([]) means confirmed no dependency.
    pub dependencies: Option<Vec<TaskId>>,
    pub editable: bool,
    pub can_be_predecessor: bool,
    pub approved_plan_key: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveMemberRead {
    Confirmed,
    Missing,
    Unreadable,
    Purged,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SprintOrder {
    pub mode: SprintRunMode,
    pub queue_state: QueueState,
    pub working: Vec<SprintOrderWorking>,
    pub not_started: Vec<SprintOrderPending>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SprintOrderWorking {
    pub task_id: TaskId,
    pub start_order: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SprintOrderPending {
    pub task_id: TaskId,
    pub rank: Option<u64>,
    pub reason: Option<String>,
    pub next: bool,
    pub conditional: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SprintRevision {
    pub revision_id: String,
    pub task_id: Option<TaskId>,
    pub status: SprintRevisionStatus,
    pub applied: bool,
    pub reason: String,
    pub started_affected: Option<Vec<TaskId>>,
    pub changes: Vec<SprintRevisionChange>,
    pub held: Vec<TaskId>,
    pub updated: Vec<TaskId>,
    pub added: Vec<TaskId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SprintRevisionStatus {
    Review,
    ChangesRequested,
    Approved,
    AwaitingOwner,
    Applied,
    Rejected,
    ApplyRefused,
    Superseded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SprintRevisionChange {
    pub op: RevisionOperation,
    pub corrects: Option<String>,
    pub member_id: Option<TaskId>,
    pub key: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub depends_on: Option<Vec<String>>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RevisionOperation {
    Update,
    Add,
    ProposeCancel,
}
