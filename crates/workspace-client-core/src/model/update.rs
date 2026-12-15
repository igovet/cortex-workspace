use super::{
    Decision, ExecutionKey, LiveSprintGraph, Machine, MachineId, ProjectFacts, ProjectKey,
    ProjectSlice, TaskKey, Version, Worker,
};
use serde::{Deserialize, Serialize};
use workspace_protocol::{
    core::MutationReceipt,
    events::{DeltaBatch, ResyncRequired},
    read::{BoardSnapshotReply, HistoryRow, ReadPage, ReadReply},
    sidebar::Snapshot,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ReadState<T> {
    Unread,
    Confirmed {
        value: T,
    },
    Stale {
        last_confirmed: T,
    },
    Refused {
        reason: String,
        last_confirmed: Option<T>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ReadScope {
    Machine(MachineId),
    Project(ProjectKey),
    Task(TaskKey),
    Execution(ExecutionKey),
}

/// Correlation metadata, separate from row equality. The client generation
/// fences machine/connection changes; a service generation scopes its cursors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadIdentity {
    pub scope: ReadScope,
    pub connection_generation: u64,
    pub service_generation: Option<String>,
    pub version: Option<Version>,
    pub high_watermark: Option<Version>,
    pub order: u64,
}

#[derive(Debug)]
pub struct ScopedProjectFacts {
    pub read: ReadIdentity,
    pub facts: ProjectFacts,
    /// Complete display worker list for an execution-scoped response, when present.
    pub workers: Option<Vec<Worker>>,
    pub plan: Option<super::TaskPlan>,
}

#[derive(Debug)]
pub enum ProjectionUpdate {
    /// This native reply carries a documented heterogeneous product payload
    /// alongside the typed board projection. It still needs normalization.
    Board(BoardSnapshotReply),
    Native(ReadReply),
    Project(ProjectSlice),
    Delta(DeltaBatch),
    LiveSprintGraph(LiveSprintGraph),
}

#[derive(Debug)]
pub struct ConversationUpdate {
    pub read: ReadIdentity,
    pub page: ReadPage<HistoryRow>,
    /// A complete same-transaction snapshot, if the service included it.
    pub decisions: Option<Vec<Decision>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefreshReason {
    Invalidated,
    Reconnected,
    ResyncRequired,
}

/// Parsed input to the store. A receipt cannot stand in for a confirmed read.
pub enum StoreInput {
    Machine {
        read: ReadIdentity,
        machine: Box<Machine>,
    },
    Projection {
        read: ReadIdentity,
        update: Box<ProjectionUpdate>,
    },
    Facts(ScopedProjectFacts),
    Conversation(ConversationUpdate),
    Decisions {
        read: ReadIdentity,
        revision: String,
        history_revision: Option<String>,
        decisions: Vec<Decision>,
    },
    Sidebar {
        read: ReadIdentity,
        snapshot: Snapshot,
    },
    Invalidate {
        scope: ReadScope,
        connection_generation: u64,
        reason: RefreshReason,
    },
    Resync {
        read: ReadIdentity,
        notice: ResyncRequired,
    },
    Receipt {
        read: ReadIdentity,
        receipt: MutationReceipt,
    },
}
