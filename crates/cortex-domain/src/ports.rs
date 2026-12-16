//! Repository ports (synchronous; the store is file IO, the app wraps calls in `spawn_blocking` if needed).
//! Aggregates are modified through `update` closures so the adapter can make read-modify-write atomic.
//! A closure error aborts the update and nothing is persisted.
use crate::kernel::*;
use crate::planning::{Plan, PlanNode};
use crate::project::Project;
use crate::settings::{Connections, Defaults, Routing, RoutingProfiles};
use crate::task::{Channel, DomainEvent, Node, Question, ReportMeta, Task};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum PortError {
    #[error("not found: {0}")]
    NotFound(String),
    #[error("already exists: {0}")]
    AlreadyExists(String),
    #[error(transparent)]
    Domain(#[from] DomainError),
    #[error("io: {0}")]
    Io(String),
    #[error("corrupt data: {0}")]
    Corrupt(String),
}
pub type PortResult<T> = Result<T, PortError>;

pub type Mutation<'a, T> = &'a mut dyn FnMut(&mut T) -> Result<(), DomainError>;

pub trait ProjectRepo {
    fn create(&self, project: &Project) -> PortResult<()>;
    /// Oldest first.
    fn list(&self) -> PortResult<Vec<Project>>;
    fn get(&self, id: &ProjectId) -> PortResult<Option<Project>>;
}

pub trait TaskRepo {
    fn create(&self, task: &Task) -> PortResult<()>;
    fn get(&self, at: &TaskRef) -> PortResult<Option<Task>>;
    /// Oldest first.
    fn list(&self, project: &ProjectId) -> PortResult<Vec<Task>>;
    fn update(&self, at: &TaskRef, f: Mutation<Task>) -> PortResult<Task>;
}

pub trait NodeRepo {
    /// Insert or replace a node.
    fn put(&self, at: &TaskRef, node: &Node) -> PortResult<()>;
    fn get(&self, at: &TaskRef, id: &NodeId) -> PortResult<Option<Node>>;
    /// Ordered by plan order.
    fn list(&self, at: &TaskRef) -> PortResult<Vec<Node>>;
    fn update(&self, at: &TaskRef, id: &NodeId, f: Mutation<Node>) -> PortResult<Node>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxMessage {
    pub at: DateTime<Utc>,
    /// `owner` | `answer` | ...
    pub from: String,
    pub text: String,
}

pub trait EventLog {
    fn append(&self, at: &TaskRef, event: &DomainEvent) -> PortResult<()>;
    fn read(&self, at: &TaskRef) -> PortResult<Vec<DomainEvent>>;
    fn push_inbox(&self, at: &TaskRef, msg: &InboxMessage) -> PortResult<()>;
    /// Returns and clears undelivered messages.
    fn take_inbox(&self, at: &TaskRef) -> PortResult<Vec<InboxMessage>>;
}

pub trait ReportStore {
    fn publish(&self, at: &TaskRef, meta: &ReportMeta, markdown: &str) -> PortResult<()>;
    fn list(&self, at: &TaskRef) -> PortResult<Vec<ReportMeta>>;
    fn get(&self, at: &TaskRef, id: &ReportId) -> PortResult<Option<(ReportMeta, String)>>;
    fn save_draft(&self, at: &TaskRef, draft_id: &str, markdown: &str) -> PortResult<()>;
    fn get_draft(&self, at: &TaskRef, draft_id: &str) -> PortResult<Option<String>>;
}

pub trait QuestionRepo {
    fn create(&self, at: &TaskRef, q: &Question) -> PortResult<()>;
    fn get(&self, at: &TaskRef, id: &QuestionId) -> PortResult<Option<Question>>;
    fn list(&self, at: &TaskRef) -> PortResult<Vec<Question>>;
    fn update(&self, at: &TaskRef, id: &QuestionId, f: Mutation<Question>) -> PortResult<Question>;
}

pub trait ChannelRepo {
    /// Stores the channel with the sha256 hex of `secret` (never the secret).
    fn create(&self, at: &TaskRef, channel: &Channel, secret: &str) -> PortResult<()>;
    /// `None` when unknown, revoked, or the secret does not match.
    fn authenticate(&self, at: &TaskRef, id: &ChannelId, secret: &str) -> PortResult<Option<Channel>>;
    fn revoke(&self, at: &TaskRef, id: &ChannelId) -> PortResult<()>;
}

/// Tool idempotency receipts keyed by actor + request_key.
pub trait RequestReceipts {
    fn get(&self, at: &TaskRef, actor: &str, key: &str) -> PortResult<Option<Value>>;
    /// First write wins; returns false if a receipt already existed.
    fn put(&self, at: &TaskRef, actor: &str, key: &str, receipt: &Value) -> PortResult<bool>;
}

pub trait TranscriptLog {
    fn append(&self, at: &TaskRef, session_id: &str, entry: &Value) -> PortResult<()>;
    fn read(&self, at: &TaskRef, session_id: &str) -> PortResult<Vec<Value>>;
}

pub trait SettingsRepo {
    fn routing(&self) -> PortResult<Routing>;
    fn save_routing(&self, r: &Routing) -> PortResult<()>;
    fn defaults(&self) -> PortResult<Defaults>;
    fn save_defaults(&self, d: &Defaults) -> PortResult<()>;
    fn connections(&self) -> PortResult<Connections>;
    fn save_connections(&self, c: &Connections) -> PortResult<()>;
    fn profiles(&self) -> PortResult<RoutingProfiles>;
    fn save_profiles(&self, p: &RoutingProfiles) -> PortResult<()>;

    /// Business rule lives in `RoutingProfiles::activate`; the adapter only persists.
    fn activate_profile(&self, name: &str) -> PortResult<()> {
        let mut profiles = self.profiles()?;
        let (routing, defaults) = profiles.activate(name)?;
        self.save_routing(&routing)?;
        if let Some(d) = defaults {
            self.save_defaults(&d)?;
        }
        self.save_profiles(&profiles)
    }
}

/// Convenience used by use cases: build nodes from an accepted plan.
pub fn nodes_from_plan(plan: &Plan) -> Result<Vec<Node>, DomainError> {
    plan.tasks().iter().enumerate().map(|(i, n): (usize, &PlanNode)| Node::from_plan(n.clone(), i as u32)).collect()
}
