//! Materialize native display references after the caller validates the binding.
use super::{bound_tool_call, resolve_with_root, DisplayUpdate, PreparedUpdate, INVALID};
use crate::CoreResult;
use std::path::Path;

/// Read a committed tool announcement by its exact journal position.
pub fn resolve_update_in(root: &Path, session: &str, seq: i64, raw: String) -> CoreResult<String> {
    resolve_with_root(|| Ok(root.to_owned()), session, seq, "update", raw)
}

impl PreparedUpdate {
    /// Bind an immutable producer line to its assigned display position.
    pub fn publish_in(
        &self,
        root: &Path,
        session: &str,
        seq: i64,
        attempt: &str,
        update: &DisplayUpdate<'_>,
    ) -> CoreResult<Option<String>> {
        self.publish_at(Some(root), session, seq, attempt, update)
    }
}

impl DisplayUpdate<'_> {
    /// Compaction markers belong to the Workspace session only. They are
    /// not tool results and have no worker stream or mirrored client row.
    pub fn store_compaction_in(
        &self,
        root: &Path,
        session: &str,
        seq: i64,
    ) -> CoreResult<String> {
        if self.value["sessionUpdate"] != "compaction_update" || self.value["status"] != "completed" {
            return Err(INVALID);
        }
        self.store_at(Some(root), session, seq, None)
    }

    /// Store the final display body if it differs from the producer's line.
    pub fn store_worker_in(
        &self,
        root: &Path,
        session: &str,
        seq: i64,
        attempt: &str,
    ) -> CoreResult<String> {
        if !bound_tool_call(self.value, attempt) {
            return Err(INVALID);
        }
        self.store_at(Some(root), session, seq, Some(attempt))
    }
}
