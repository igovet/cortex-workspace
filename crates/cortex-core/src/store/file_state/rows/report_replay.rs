//! Read a worker publication receipt and its draft from one committed prefix.

use super::{column, scan_generation, Cell, Change, Record};
use crate::{
    store::{documents::Published, file_state::generation},
    CoreError, CoreResult, Store,
};

const INVALID: CoreError = CoreError::Refused("unsupported_storage");

struct Lookup<'a> {
    table: &'static str,
    filters: &'a [(&'static str, &'a str)],
    fields: &'static [&'static str],
    found: Option<(i64, Record)>,
}

impl Lookup<'_> {
    fn insert(&mut self, columns: &[String], row: &[Cell]) -> CoreResult<()> {
        let field = |name| {
            column(columns, name)
                .and_then(|index| row.get(index))
                .ok_or(INVALID)
        };
        for &(name, expected) in self.filters {
            let Cell::Text(value) = field(name)? else {
                return Err(INVALID);
            };
            if value != expected {
                return Ok(());
            }
        }
        let Cell::Integer(rowid) = field("rowid")? else {
            return Err(INVALID);
        };
        if self.found.is_some() {
            return Err(INVALID);
        }
        let values = self
            .fields
            .iter()
            .map(|name| field(name).cloned())
            .collect::<CoreResult<Record>>()?;
        self.found = Some((*rowid, values));
        Ok(())
    }

    fn remove(&mut self, touched: &[Record]) -> CoreResult<()> {
        for key in touched {
            let [Cell::Integer(rowid)] = key.as_slice() else {
                return Err(INVALID);
            };
            if self.found.as_ref().is_some_and(|(found, _)| found == rowid) {
                self.found = None;
            }
        }
        Ok(())
    }
}

pub(in crate::store) type PublishedDraft = (Published, String, String, String, String);

impl Store {
    /// Outer absence means legacy storage. Inner absence means the exact
    /// receipt key is absent in the committed format-13 generation.
    pub(in crate::store) fn file_report_replay(
        &self,
        id: &str,
        scope: &str,
        key: &str,
        digest: &str,
    ) -> CoreResult<Option<Option<PublishedDraft>>> {
        let Some(state) = &self.file_state else {
            return Ok(None);
        };
        let _access = self.access()?;
        let generation = {
            let replica = state.replica.lock().map_err(|_| INVALID)?;
            generation(&replica.selector)?
        };
        let checkout = self
            .key
            .root()
            .to_str()
            .ok_or(CoreError::Refused("invalid_project"))?;
        let mut receipt = Lookup {
            table: "deliveries",
            filters: &[
                ("scope", scope),
                ("operation", "write_report"),
                ("delivery_key", key),
            ],
            fields: &["digest", "response"],
            found: None,
        };
        let mut draft = Lookup {
            table: "drafts",
            filters: &[("id", id)],
            fields: &["path", "published_digest", "task_id", "owner_thread_id"],
            found: None,
        };
        scan_generation(&self.key.directory(), &generation, checkout, |change| {
            match change {
                Change::Reset => {
                    receipt.found = None;
                    draft.found = None;
                }
                Change::Row {
                    table,
                    columns,
                    row,
                } => {
                    if let Some(lookup) = [&mut receipt, &mut draft]
                        .into_iter()
                        .find(|lookup| lookup.table == table)
                    {
                        lookup.insert(columns, row)?;
                    }
                }
                Change::Delta {
                    table,
                    columns,
                    touched,
                    rows,
                } => {
                    if let Some(lookup) = [&mut receipt, &mut draft]
                        .into_iter()
                        .find(|lookup| lookup.table == table)
                    {
                        lookup.remove(touched)?;
                        for row in rows {
                            lookup.insert(columns, row)?;
                        }
                    }
                }
                Change::Sequences(_) | Change::Activity(_) => {}
            }
            Ok(())
        })?;
        let Some((_, receipt)) = receipt.found else {
            return Ok(Some(None));
        };
        let [Cell::Text(saved_digest), Cell::Text(response)] = receipt.as_slice() else {
            return Err(INVALID);
        };
        if saved_digest != digest {
            return Err(CoreError::Refused("delivery_conflict"));
        }
        let published = serde_json::from_str(response)?;
        let (_, draft) = draft.found.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        let [Cell::Text(path), Cell::Text(content), Cell::Text(task), Cell::Text(owner)] =
            draft.as_slice()
        else {
            return Err(INVALID);
        };
        Ok(Some(Some((
            published,
            path.clone(),
            content.clone(),
            task.clone(),
            owner.clone(),
        ))))
    }
}
