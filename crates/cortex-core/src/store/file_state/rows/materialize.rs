//! Commit one admitted plain draft, including its receipt, task options and
//! both project notifications, at a single durable generation head.
use super::{
    draft_keys::DraftKeys,
    draft_rows::{draft_rows, DraftRowIds},
    notifications::NotificationReader,
    Batch, Cell,
};
use crate::{
    store::{
        file_state::{generation, log},
        locks::AccessLock,
    },
    CoreError, CoreResult, OpenMode, Store,
};
use serde_json::Value;
use std::{path::Path, time::Duration};

const INVALID: CoreError = CoreError::Refused("unsupported_storage");
#[derive(Default)]
pub(in crate::store::file_state) struct Materializer {
    keys: DraftKeys,
    events: NotificationReader,
}

impl Materializer {
    fn refresh(&mut self, root: &Path, id: &str, project_root: &str) -> CoreResult<()> {
        self.keys.refresh(root, id, project_root)?;
        self.events.refresh(root, id, project_root)
    }
}

impl Store {
    pub(in crate::store) fn commit_file_draft(
        &self,
        project: &str,
        actor: &str,
        command: &Value,
        receipt: &Value,
        task: &str,
    ) -> CoreResult<bool> {
        let Some(state) = self.file_state.as_ref() else {
            return Ok(false);
        };
        if self.read_lane
            || matches!(
                self.mode,
                OpenMode::LiveReadOnly | OpenMode::InspectImmutable
            )
        {
            return Err(CoreError::Refused("storage_read_lane"));
        }
        let _access = self.access()?;
        let root = self.key.directory();
        let logical = self.key.root().to_str().ok_or(INVALID)?;
        let checkout = self.key.checkout_root().to_str().ok_or(INVALID)?;
        let request = command["requestId"].as_str().ok_or(INVALID)?;
        let (shared, id) = {
            let replica = state.replica.lock().map_err(|_| INVALID)?;
            (replica.shared.clone(), generation(&replica.selector)?)
        };
        let writers = shared
            .lock()
            .map_err(|_| INVALID)?
            .as_mut()
            .ok_or(INVALID)?
            .materializer
            .clone();
        let mut writer = writers.lock().map_err(|_| INVALID)?;
        // Decode the cold prefix outside the write fence, then catch up
        // under the fence before assigning any project-wide sequence.
        writer.refresh(&root, &id, logical)?;
        // A task publisher can enter after ordered_draft's probe. Give it
        // time to finish before assigning any keys. Never retry publication.
        let _lock = AccessLock::acquire(
            &root.join(".file-state.lock"),
            false,
            true,
            self.sqlite_wait.min(Duration::from_secs(2)),
        )?;
        {
            let replica = state.replica.lock().map_err(|_| INVALID)?;
            if generation(&replica.selector)? != id {
                return Err(CoreError::Refused("busy"));
            }
        }
        writer.refresh(&root, &id, logical)?;
        let keys = &writer.keys;
        if keys.cursor().position() != writer.events.cursor().position() {
            return Err(INVALID);
        }
        let digest = crate::digest(&serde_json::to_vec(command)?);
        if !keys.request_absent(project, actor, request) {
            // A crash can leave the command file after the durable head was
            // published. Never allocate a second task for that receipt.
            if let Some((saved, encoded)) = self
                .file_draft_admission(project, actor, request)?
                .ok_or(INVALID)?
            {
                if saved == digest && serde_json::from_str::<Value>(&encoded)? == *receipt {
                    return Ok(true);
                }
                return Err(CoreError::Refused("owner_command_receipt_mismatch"));
            }
        }
        if !keys.task_absent(task) {
            return Ok(false);
        }
        let mut project_row = keys
            .project(project)
            .ok_or(CoreError::Refused("unauthorized"))?
            .clone();
        if command["projectId"] != project || command["actorId"] != actor {
            return Err(CoreError::Refused("unauthorized"));
        }
        let Some(Cell::Integer(current)) = project_row.last_mut() else {
            return Err(INVALID);
        };
        // Typed activity increments the project version without a project row image.
        let version = writer.events.project_version(project)?;
        *current = version;
        let next = |table| {
            keys.max_key(table)
                .unwrap_or(0)
                .checked_add(1)
                .ok_or(INVALID)
        };
        let Some(mut sequences) = keys.sequences().clone() else {
            return Ok(false);
        };
        let mut task_sequence = next("workspace_tasks")?;
        if let Some((_, _, prior)) = sequences
            .iter_mut()
            .find(|(_, name, _)| name == "workspace_tasks")
        {
            task_sequence = task_sequence.max(prior.checked_add(1).ok_or(INVALID)?);
            *prior = task_sequence;
        } else {
            let rowid = sequences
                .iter()
                .map(|r| r.0)
                .max()
                .unwrap_or(0)
                .checked_add(1)
                .ok_or(INVALID)?;
            sequences.push((rowid, "workspace_tasks".into(), task_sequence));
        }
        let ids = DraftRowIds {
            task_sequence,
            options: next("workspace_task_options")?,
            options_hot: next("workspace_task_options_hot")?,
            request: next("workspace_requests")?,
        };
        let mut tables = draft_rows(command, receipt, &project_row, checkout, task, &digest, ids)?;
        tables.extend(writer.events.draft_outbox(
            project,
            &[
                (task, "task", 1),
                (project, "unknown", version.checked_add(1).ok_or(INVALID)?),
            ],
        )?);
        tables.sort_by(|a, b| a.name.cmp(&b.name));
        let bytes = serde_json::to_vec(&Batch {
            snapshot: false,
            tables,
            sequences: Some(sequences),
        })?;
        let mut cursor = keys.cursor().clone();
        log::publish_routed(&root, &id, &mut cursor, [(None, bytes.as_slice())], || {
            Ok(())
        })?;
        drop(_lock);
        self.key.notify_committed();
        Ok(true)
    }
}
