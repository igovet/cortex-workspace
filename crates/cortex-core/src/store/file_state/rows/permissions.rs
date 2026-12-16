//! Read one permission receipt from the committed generation.

use super::{column, scan_generation, Cell, Change, Record};
use crate::{CoreError, CoreResult, Store};

const TABLE: &str = "permission_receipts";
const INVALID: CoreError = CoreError::Refused("unsupported_storage");

impl Store {
    /// Read the outcome for an exact receipt identity. The caller must bind
    /// that identity to its authority before using this internal store read.
    pub fn permission_receipt_outcome(
        &self,
        task: &str,
        attempt: &str,
        tool_call_ref: &str,
    ) -> CoreResult<Option<String>> {
        let Some(state) = &self.file_state else {
            return self.read(|db| {
                crate::permission_decisions::receipt_outcome_tx(db, task, attempt, tool_call_ref)
            });
        };
        let _access = self.access()?;
        let generation = {
            let replica = state
                .replica
                .lock()
                .map_err(|_| CoreError::Refused("storage_unavailable"))?;
            super::super::generation(&replica.selector)?
        };
        let root = self
            .key()
            .root()
            .to_str()
            .ok_or(CoreError::Refused("invalid_project"))?;
        let mut selected = Receipt {
            task,
            attempt,
            tool_call_ref,
            row: None,
        };
        scan_generation(&self.key().directory(), &generation, root, |change| {
            selected.apply(change)
        })?;
        Ok(selected.row.map(|(_, outcome)| outcome))
    }
}

struct Receipt<'a> {
    task: &'a str,
    attempt: &'a str,
    tool_call_ref: &'a str,
    row: Option<(i64, String)>,
}

impl Receipt<'_> {
    fn observe(&mut self, columns: &[String], row: &[Cell]) -> CoreResult<()> {
        let field = |name| {
            column(columns, name)
                .and_then(|i| row.get(i))
                .ok_or(INVALID)
        };
        for (name, expected) in [
            ("task_id", self.task),
            ("attempt_id", self.attempt),
            ("tool_call_ref", self.tool_call_ref),
        ] {
            let Cell::Text(value) = field(name)? else {
                return Err(INVALID);
            };
            if value != expected {
                return Ok(());
            }
        }
        let (Cell::Integer(rowid), Cell::Text(outcome)) = (field("rowid")?, field("host_outcome")?)
        else {
            return Err(INVALID);
        };
        if self.row.is_some()
            || !matches!(outcome.as_str(), "allow_once" | "reject_once" | "cancelled")
        {
            return Err(INVALID);
        }
        self.row = Some((*rowid, outcome.clone()));
        Ok(())
    }

    fn remove_touched(&mut self, touched: &[Record]) -> CoreResult<()> {
        for key in touched {
            let [Cell::Integer(rowid)] = key.as_slice() else {
                return Err(INVALID);
            };
            if self
                .row
                .as_ref()
                .is_some_and(|(selected, _)| selected == rowid)
            {
                self.row = None;
            }
        }
        Ok(())
    }

    fn apply(&mut self, change: Change<'_>) -> CoreResult<()> {
        match change {
            Change::Reset => self.row = None,
            Change::Row {
                table: TABLE,
                columns,
                row,
            } => self.observe(columns, row)?,
            Change::Delta {
                table: TABLE,
                columns,
                touched,
                rows,
            } => {
                self.remove_touched(touched)?;
                for row in rows {
                    self.observe(columns, row)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

mod write;
pub use write::PermissionReceipt;
pub(in crate::store::file_state) use write::WorkerAuthorityReaders;
