//! Task bounded context: Task aggregate, Node aggregate, questions, reports, channels, events.
pub mod channel;
pub mod event;
pub mod node;
pub mod question;
pub mod report;
pub mod scheduler;
pub mod aggregate;
pub use channel::{Channel, ChannelRole};
pub use event::DomainEvent;
pub use node::{Node, NodeKind, NodeStatus};
pub use question::{Question, QuestionSource};
pub use report::ReportMeta;
pub use scheduler::{active_nodes, blocked_nodes, ready_nodes};
pub use aggregate::{Task, TaskOptions, TaskState, MAX_REPLANS, MAX_REVIEW_CYCLES, MAX_VERIFICATION_FIXES};
