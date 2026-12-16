//! Admission guard for the file-backed native start path.
//!
//! The guard deliberately does not make a scheduling decision.  It only records
//! whether the committed input contains data which the small direct-start
//! writer cannot prove safe to handle.  The caller then falls back to the
//! complete coordinator/runtime path for that input.

use super::Change;
use crate::{error::refuse, CoreResult};
use std::collections::BTreeSet;

/// Facts observed while reading one committed generation.
#[derive(Default)]
pub(super) struct Guard {
    tables: BTreeSet<String>,
    reset: bool,
    unsupported: bool,
}

impl Guard {
    /// Observe one typed file-state change.  Identity arguments are accepted by
    /// this layer so a later caller can add binding checks without changing the
    /// replay interface.
    pub(super) fn observe(
        &mut self,
        change: &Change<'_>,
        _project: &str,
        _actor: &str,
        _request: &str,
        _draft: &str,
    ) -> CoreResult<()> {
        match change {
            Change::Reset => self.reset = true,
            Change::Row { table, .. }
            | Change::Delta { table, .. } => {
                self.tables.insert((*table).to_owned());
                if !direct_start_table(table) {
                    self.unsupported = true;
                }
            }
            Change::Sequences(_) | Change::Activity(_) => {}
        }
        Ok(())
    }

    /// Return whether the direct writer has enough evidence to proceed.
    pub(super) fn supported(&self) -> CoreResult<bool> {
        if !self.reset {
            return Ok(false);
        }
        Ok(!self.unsupported)
    }

    /// Require direct-start support, retaining a typed refusal for the caller
    /// that wants to use the normal transactional path.
    pub(super) fn require_supported(&self) -> CoreResult<()> {
        if self.supported()? {
            Ok(())
        } else {
            Err(refuse("native_start_file_input_unsupported"))
        }
    }
}

fn direct_start_table(table: &str) -> bool {
    matches!(
        table,
        "workspace_projects"
            | "workspace_tasks"
            | "workspace_task_options"
            | "workspace_requests"
            | "workspace_starts"
            | "workspace_executions"
            | "acp_host_sessions"
            | "runtime_tasks"
            | "runtime_events"
            | "task_owners"
            | "publications"
            | "project_publications"
            | "workspace_outbox"
            | "outbox"
            | "routing_snapshots"
            | "routing_events"
    )
}
