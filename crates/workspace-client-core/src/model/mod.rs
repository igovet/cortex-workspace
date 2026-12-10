//! Client records and scoped identities. A record is not a grant of authority.

mod conversation;
mod ids;
mod machine;
mod presentation;
mod project;
mod repository;
mod result;
mod settings;
mod sprint;
mod task;
mod update;

pub use conversation::*;
pub use ids::*;
pub use machine::*;
pub use presentation::*;
pub use project::*;
pub use repository::*;
pub use result::*;
pub use settings::*;
pub use sprint::*;
pub use task::*;
pub use update::*;

pub use workspace_protocol::core::{TaskState, Version};
pub use workspace_protocol::read::{DraftBinding, HistoryRow, TaskProjection};

#[cfg(test)]
mod tests;
