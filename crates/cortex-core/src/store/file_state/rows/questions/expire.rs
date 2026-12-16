//! Settle a timed-out consultation at the prefix that proved it current.

use super::ConsultationWait;
use crate::{
    lifecycle::waits::question_consultation::SETTLED, CoreError, CoreResult, OpenMode, Store,
};
use serde_json::{json, Value};

impl Store {
    /// Outer None leaves the transactional path available for format 12,
    /// unsupported facts, or a conflict before publication. Inner None
    /// means delivery or a memory wait has deferred the admission timeout.
    pub fn file_expire_question_consultation(
        &self,
        task: &str,
        proposal: &str,
        waiting_for_delivery: bool,
        reason: &str,
    ) -> CoreResult<Option<Option<Value>>> {
        if self.file_state.is_none() {
            return Ok(None);
        }
        if self.read_lane
            || matches!(
                self.mode,
                OpenMode::LiveReadOnly | OpenMode::InspectImmutable
            )
        {
            return Err(CoreError::Refused("storage_read_lane"));
        }
        Ok(self
            .with_question_reader(|reader, root, generation, checkout| {
                match reader
                    .consultation
                    .read(root, generation, checkout, task, proposal)?
                {
                    Some(ConsultationWait::Settled(decision)) => Ok(Some(Some(decision))),
                    Some(ConsultationWait::Open {
                        delivered,
                        waiting_for_memory,
                    }) => {
                        if waiting_for_delivery && (delivered || waiting_for_memory) {
                            return Ok(Some(None));
                        }
                        let decision = json!({
                            "proposal": proposal,
                            "disposition": "unresolved",
                            "reason": reason,
                        });
                        let published = self.append_guarded_event(
                            task,
                            SETTLED,
                            &decision,
                            generation,
                            reader.consultation.cursor(),
                        )?;
                        Ok(published.then_some(Some(decision)))
                    }
                    Some(ConsultationWait::Stale) | None => Ok(None),
                }
            })?
            .flatten())
    }
}
