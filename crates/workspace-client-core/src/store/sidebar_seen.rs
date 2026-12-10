use crate::model::{Capabilities, ProjectKey};
use workspace_protocol::sidebar::{Mark, Snapshot};

pub use workspace_protocol::sidebar::LIMIT as SIDEBAR_LIMIT;
pub const RETRY_MS: u64 = 3_000;
pub const CONCURRENCY: usize = 4;
pub const SEEN_CHANGES_KEY: &str = "cw.seen-sidebar-changes";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SidebarAvailability {
    #[default]
    Pending,
    Legacy,
    Shared,
}

impl SidebarAvailability {
    pub fn from_capabilities(capabilities: Option<&Capabilities>) -> Self {
        match capabilities {
            None => Self::Pending,
            Some(caps)
                if caps.methods.contains("sidebar.read")
                    && caps.methods.contains("sidebar.markSeen") =>
            {
                Self::Shared
            }
            Some(_) => Self::Legacy,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidebarEffect {
    Read {
        project: ProjectKey,
        correlation: u64,
    },
    Mark {
        project: ProjectKey,
        correlation: u64,
        baseline: Option<Vec<Mark>>,
        marks: Vec<Mark>,
    },
    MigrationConfirmed(ProjectKey),
}

pub fn validate_snapshot(snapshot: &Snapshot) -> Result<(), &'static str> {
    if snapshot.valid() {
        Ok(())
    } else {
        Err("Invalid sidebar state")
    }
}
