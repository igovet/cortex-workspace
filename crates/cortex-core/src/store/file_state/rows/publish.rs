//! Commit a prepared change only if its input is still the committed prefix.
use super::Batch;
use crate::{
    store::{
        file_state::{generation, log},
        locks::AccessLock,
    },
    CoreError, CoreResult, OpenMode, Store,
};
use std::time::Duration;

impl Store {
    /// Caller holds access and derives all row images from the same cursor.
    /// False is a pre-commit conflict. Errors during publication must instead
    /// be reconciled against the durable receipt before issuing another write.
    pub(super) fn publish_file_change(
        &self,
        id: &str,
        cursor: &log::Cursor,
        batch: &Batch,
    ) -> CoreResult<bool> {
        if self.read_lane
            || matches!(
                self.mode,
                OpenMode::LiveReadOnly | OpenMode::InspectImmutable
            )
        {
            return Err(CoreError::Refused("storage_read_lane"));
        }
        const INVALID: CoreError = CoreError::Refused("unsupported_storage");
        let state = self.file_state.as_ref().ok_or(INVALID)?;
        if batch.tables.is_empty() {
            return Err(INVALID);
        }
        super::direct_delta::validate_delta(batch)?;
        let root = self.key.directory();
        // Even a change that allocates no new autoincrement keys must carry
        // the complete sequence image for this exact prefix. Never reset a
        // counter or borrow one from a concurrent publication.
        let bytes = if batch.sequences.is_none() {
            let shared = state.replica.lock().map_err(|_| INVALID)?.shared.clone();
            let keys = shared
                .lock()
                .map_err(|_| INVALID)?
                .as_ref()
                .ok_or(INVALID)?
                .publication_keys
                .clone();
            let mut keys = keys.lock().map_err(|_| INVALID)?;
            keys.refresh(&root, id, self.key.root().to_str().ok_or(INVALID)?)?;
            if keys.cursor().position() != cursor.position() {
                return Ok(false);
            }
            let sequences = keys.sequences().clone().ok_or(INVALID)?;
            serde_json::to_vec(&Batch {
                snapshot: false,
                tables: batch.tables.clone(),
                sequences: Some(sequences),
            })?
        } else {
            serde_json::to_vec(batch)?
        };
        let lock = match AccessLock::acquire(
            &root.join(".file-state.lock"),
            false,
            true,
            Duration::ZERO,
        ) {
            Ok(lock) => lock,
            Err(error) if error.code() == "busy" => return Ok(false),
            Err(error) => return Err(error),
        };
        {
            let replica = state.replica.lock().map_err(|_| INVALID)?;
            if generation(&replica.selector)? != id {
                return Ok(false);
            }
        }
        if log::changes(&root, id, cursor)?.is_some() {
            return Ok(false);
        }
        log::publish_routed(
            &root,
            id,
            &mut cursor.clone(),
            [(None, bytes.as_slice())],
            || Ok(()),
        )?;
        drop(lock);
        self.key.notify_committed();
        Ok(true)
    }
}
