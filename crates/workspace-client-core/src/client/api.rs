use crate::model::{
    Capabilities, ConnectionInfo, DirectorySearch, ExecutionKey, FolderListing, MachineId,
    MachineOverview, Project, ProjectKey, ProjectStatus, ReadIdentity, ReadScope, ReportTitle,
    RepositorySnapshot, SprintKey, StoreInput, TaskKey,
};
use workspace_protocol::{
    core::{CoreCommand, CoreQuery, RequestEnvelope},
    read::HistoryFollowRequest,
    sidebar::Mark,
};

/// Locally allocated correlation, not an authoritative machine request ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RequestId(pub u64);

/// Local handle for one scoped live stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SubscriptionId(pub u64);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReportRead {
    pub reader_request: u64,
    pub execution: ExecutionKey,
    pub report_id: String,
    pub cursor: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReportContent {
    pub title: String,
    pub content: String,
    pub next_cursor: Option<String>,
}

/// Typed client intents. Implementations validate and authorize the selected
/// operation; this type does not grant remote or native capabilities.
pub enum ClientRequest {
    Capabilities {
        machine: MachineId,
    },
    Projects {
        machine: MachineId,
    },
    Board {
        project: ProjectKey,
    },
    ProjectStatus {
        project: ProjectKey,
    },
    /// A deferring read. Pending inspections can be settled explicitly.
    ProjectFacts {
        scope: ReadScope,
    },
    /// Open plan disclosure only. Other product reads request compact progress.
    PlanFacts {
        reader_request: u64,
        execution: ExecutionKey,
        cursor: Option<u64>,
    },
    SettledProjectFacts {
        scope: ReadScope,
    },
    /// Kept separate so a slow Git read does not delay a task or product read.
    RepositoryFacts {
        project: ProjectKey,
    },
    MachineOverview {
        machine: MachineId,
    },
    /// The machine's settings as the Settings pages show them (`config.read`), an
    /// owner read that changes nothing.
    MachineSettings {
        machine: MachineId,
    },
    SearchDirectories {
        machine: MachineId,
        session: String,
        query: String,
        limit: Option<u16>,
    },
    ListFolders {
        project: ProjectKey,
        checkout_id: String,
        dirs: Vec<String>,
        overview: bool,
    },
    ReportTitle {
        task: TaskKey,
        report_id: String,
    },
    ReportPage(ReportRead),
    LiveSprintGraph {
        sprint: SprintKey,
    },
    Query {
        project: ProjectKey,
        request: RequestEnvelope<CoreQuery>,
    },
    Command {
        project: ProjectKey,
        request: RequestEnvelope<CoreCommand>,
    },
    SidebarRead {
        project: ProjectKey,
    },
    SidebarMarkSeen {
        project: ProjectKey,
        baseline: Option<Vec<Mark>>,
        marks: Vec<Mark>,
    },
    Subscribe {
        scope: ReadScope,
    },
    /// A complete, paged decision read. Pass the history frame's revision
    /// when filling its omitted decision snapshot.
    Decisions {
        execution: ExecutionKey,
        expected_revision: Option<String>,
    },
    FollowHistory {
        execution: ExecutionKey,
        request: HistoryFollowRequest,
    },
    NextHistoryFrame {
        subscription: SubscriptionId,
    },
}

pub enum ClientReply {
    Capabilities(Capabilities),
    Projects(Vec<Project>),
    ProjectStatus(ProjectStatus),
    Repository(RepositorySnapshot),
    MachineOverview(MachineOverview),
    /// The settings read model (`{config, connections, ...}`); its files use different
    /// saved schemas, so it stays JSON (see `views::settings`).
    MachineSettings(serde_json::Value),
    DirectorySearch(DirectorySearch),
    FolderListing(FolderListing),
    ReportTitle(ReportTitle),
    ReportPage(ReportContent),
    PlanPage(crate::model::TaskPlan),
    /// A validated wire-1 receipt, not a confirmed read. Unlike a native Core
    /// receipt, this may not carry an owner epoch.
    WireReceipt(workspace_protocol::Receipt),
    Store(Box<StoreInput>),
    Subscribed(SubscriptionId),
}

pub enum ClientEvent {
    Connection {
        machine: MachineId,
        generation: u64,
        info: ConnectionInfo,
    },
    Reply {
        request: RequestId,
        read: ReadIdentity,
        result: Result<ClientReply, ClientError>,
    },
    Subscription {
        subscription: SubscriptionId,
        input: Box<StoreInput>,
    },
    SubscriptionEnded {
        subscription: SubscriptionId,
        error: Option<ClientError>,
    },
}

/// A refusal is an observed service answer. A lost action response is not a
/// refusal or a reason to automatically repeat the action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientError {
    Refused { code: String, message: String },
    Unavailable { reason: String },
    Disconnected,
    OutcomeUnknown,
    InvalidMessage,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitError {
    Full,
    Closed,
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InboxError {
    Empty,
    Closed,
}

/// Exclusive, non-blocking receive side of the client mailbox.
pub struct ClientInbox {
    receiver: tokio::sync::mpsc::Receiver<ClientEvent>,
}

impl ClientInbox {
    pub fn new(receiver: tokio::sync::mpsc::Receiver<ClientEvent>) -> Self {
        Self { receiver }
    }

    pub(crate) async fn recv(&mut self) -> Option<ClientEvent> {
        self.receiver.recv().await
    }

    pub fn try_recv(&mut self) -> Result<ClientEvent, InboxError> {
        use tokio::sync::mpsc::error::TryRecvError;
        self.receiver.try_recv().map_err(|error| match error {
            TryRecvError::Empty => InboxError::Empty,
            TryRecvError::Disconnected => InboxError::Closed,
        })
    }

    /// Bound work per drain even when the producer keeps filling the mailbox.
    pub fn drain(&mut self, limit: usize) -> impl Iterator<Item = ClientEvent> + '_ {
        std::iter::from_fn(|| self.try_recv().ok()).take(limit)
    }
}

/// One client handle for either backend. The implementation owns I/O and
/// decoding off the caller's thread and returns parsed data through its inbox.
pub trait WorkspaceClient: Send + Sync {
    fn try_submit(&self, request: ClientRequest) -> Result<RequestId, SubmitError>;

    /// Stop waiting for the request locally; this does not undo a machine action.
    fn try_cancel(&self, request: RequestId) -> Result<(), SubmitError>;

    fn try_unsubscribe(&self, subscription: SubscriptionId) -> Result<(), SubmitError>;

    /// Request local shutdown without waiting for I/O or stopping machine work.
    fn close(&self);
}
