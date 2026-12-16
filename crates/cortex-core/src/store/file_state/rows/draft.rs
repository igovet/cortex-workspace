//! Read owner draft admission from the committed generation.

use super::{binding::Binding, column, scan_changes, Cell, Change, Record};
use crate::store::file_state::{generation, log};
use crate::{error::refuse, CoreError, CoreResult, Store};
use sha2::{Digest, Sha256};
use std::{mem::size_of, path::Path};

const INVALID: CoreError = CoreError::Refused("unsupported_storage");
const FILTER_WORDS: usize = 128 * 1024 / size_of::<u64>();
const MAX_CACHED_RECEIPT: usize = 64 * 1024;
type Receipt = (String, String);
type Request<'a> = (&'a str, &'a str, &'a str);

impl Store {
    /// Outer None is a legacy store. Inner None is an authorized fresh request.
    pub(crate) fn file_draft_admission(
        &self,
        project: &str,
        actor: &str,
        request: &str,
    ) -> CoreResult<Option<Option<Receipt>>> {
        let Some(state) = &self.file_state else {
            return Ok(None);
        };
        let _access = self.access()?;
        let (shared, id) = {
            let replica = state
                .replica
                .lock()
                .map_err(|_| CoreError::Refused("storage_unavailable"))?;
            (replica.shared.clone(), generation(&replica.selector)?)
        };
        let reader = {
            let mut position = shared
                .lock()
                .map_err(|_| CoreError::Refused("storage_unavailable"))?;
            position
                .as_mut()
                .ok_or(CoreError::Refused("storage_unavailable"))?
                .draft
                .get_or_insert_with(Default::default)
                .clone()
        };
        let logical_root = self
            .key()
            .root()
            .to_str()
            .ok_or(CoreError::Refused("invalid_project"))?;
        let checkout = self.key().checkout_root().to_string_lossy();
        let result = reader
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?
            .read(
                &self.key().directory(),
                &id,
                logical_root,
                &checkout,
                (project, actor, request),
            )?;
        Ok(Some(result))
    }
}

fn filter_bits(request: Request<'_>) -> impl Iterator<Item = (usize, u64)> {
    let mut digest = Sha256::new();
    for part in [request.0, request.1, request.2] {
        digest.update((part.len() as u64).to_le_bytes());
        digest.update(part.as_bytes());
    }
    let digest: [u8; 32] = digest.finalize().into();
    (0..6).map(move |index| {
        let start = 4 * index;
        let bits = u32::from_le_bytes(digest[start..start + 4].try_into().unwrap()) as usize;
        ((bits / 64) % FILTER_WORDS, 1 << (bits % 64))
    })
}

struct Row<'a>(&'a [String], &'a [Cell]);

impl Row<'_> {
    fn field(&self, name: &str) -> CoreResult<&Cell> {
        column(self.0, name)
            .and_then(|index| self.1.get(index))
            .ok_or(INVALID)
    }

    fn text(&self, name: &str) -> CoreResult<&str> {
        match self.field(name)? {
            Cell::Text(text) => Ok(text),
            _ => Err(INVALID),
        }
    }

    fn rowid(&self) -> CoreResult<i64> {
        match self.field("rowid")? {
            Cell::Integer(id) => Ok(*id),
            _ => Err(INVALID),
        }
    }

    fn request(&self) -> CoreResult<Request<'_>> {
        Ok((
            self.text("project_id")?,
            self.text("actor_id")?,
            self.text("request_id")?,
        ))
    }
}

#[derive(Default)]
pub(in crate::store::file_state) struct DraftReader {
    generation: String,
    checkout: String,
    cursor: log::Cursor,
    binding: Binding,
    project: Option<(i64, (String, String))>,
    // Historical request IDs only. Deletions can cause false positives, so
    // a match is resolved from verified rows before replay or refusal.
    filter: Vec<u64>,
    last_request: Option<(String, String, String)>,
    receipt: Option<(i64, Receipt)>,
}

impl DraftReader {
    fn read(
        &mut self,
        root: &Path,
        generation: &str,
        logical_root: &str,
        checkout: &str,
        request: Request<'_>,
    ) -> CoreResult<Option<Receipt>> {
        if self.generation != generation || self.checkout != checkout {
            *self = Self {
                generation: generation.to_owned(),
                checkout: checkout.to_owned(),
                filter: vec![0; FILTER_WORDS],
                ..Self::default()
            };
        }
        let result = self.refresh(root, generation, logical_root, checkout, request);
        if result.is_err() {
            *self = Self::default();
        }
        result?;
        let authorized = self
            .project
            .as_ref()
            .is_some_and(|(_, (project, actor))| project == request.0 && actor == request.1);
        let receipt = if self.receipt.as_ref().is_some_and(|(_, (digest, body))| {
            digest.len().saturating_add(body.len()) > MAX_CACHED_RECEIPT
        }) {
            self.last_request = None;
            self.receipt.take().map(|(_, receipt)| receipt)
        } else {
            self.receipt.as_ref().map(|(_, receipt)| receipt.clone())
        };
        if !authorized {
            return refuse("unauthorized");
        }
        Ok(receipt)
    }

    fn refresh(
        &mut self,
        root: &Path,
        generation: &str,
        logical_root: &str,
        checkout: &str,
        request: Request<'_>,
    ) -> CoreResult<()> {
        if self
            .last_request
            .as_ref()
            .map(|(p, a, r)| (p.as_str(), a.as_str(), r.as_str()))
            != Some(request)
        {
            self.receipt = None;
            if filter_bits(request).all(|(word, bit)| self.filter[word] & bit != 0) {
                self.cursor = log::Cursor::default();
            }
            self.last_request = Some((
                request.0.to_owned(),
                request.1.to_owned(),
                request.2.to_owned(),
            ));
        }
        let mut binding_dirty = false;
        let next = scan_changes(
            root,
            generation,
            &self.cursor,
            &mut self.binding,
            |change| {
                match change {
                    Change::Reset => {
                        self.project = None;
                        self.receipt = None;
                        self.filter.fill(0);
                        binding_dirty = true;
                    }
                    Change::Row {
                        table,
                        columns,
                        row,
                    } => Self::observe(
                        &mut self.project,
                        &mut self.receipt,
                        &mut self.filter,
                        checkout,
                        request,
                        table,
                        Row(columns, row),
                    )?,
                    Change::Delta {
                        table,
                        columns,
                        touched,
                        rows,
                    } => {
                        binding_dirty |= matches!(table, "tasks" | "workspace_checkout_roots")
                            && (!touched.is_empty() || !rows.is_empty());
                        match table {
                            "workspace_projects" => Self::remove(&mut self.project, touched)?,
                            "workspace_requests" => Self::remove(&mut self.receipt, touched)?,
                            _ => return Ok(()),
                        }
                        for row in rows {
                            Self::observe(
                                &mut self.project,
                                &mut self.receipt,
                                &mut self.filter,
                                checkout,
                                request,
                                table,
                                Row(columns, row),
                            )?;
                        }
                    }
                    Change::Activity(_) | Change::Sequences(_) => {}
                }
                Ok(())
            },
        )?;
        if binding_dirty {
            self.binding.validate(logical_root)?;
        }
        match next {
            Some(next) => self.cursor.advance(next),
            None if self.cursor.position().0 == 0 => return refuse("file_state_log_corrupt"),
            None => (),
        }
        Ok(())
    }

    fn observe(
        project: &mut Option<(i64, (String, String))>,
        receipt: &mut Option<(i64, Receipt)>,
        filter: &mut [u64],
        checkout: &str,
        request: Request<'_>,
        table: &str,
        row: Row<'_>,
    ) -> CoreResult<()> {
        match table {
            "workspace_projects" if row.text("project_root")? == checkout => {
                if project.is_some() {
                    return Err(INVALID);
                }
                *project = Some((
                    row.rowid()?,
                    (
                        row.text("project_id")?.to_owned(),
                        row.text("activated_by")?.to_owned(),
                    ),
                ));
            }
            "workspace_requests" => {
                // Request IDs belong to one namespace across all operations.
                let key = row.request()?;
                for (word, bit) in filter_bits(key) {
                    filter[word] |= bit;
                }
                if key == request {
                    if receipt.is_some() {
                        return Err(INVALID);
                    }
                    *receipt = Some((
                        row.rowid()?,
                        (
                            row.text("digest")?.to_owned(),
                            row.text("receipt_json")?.to_owned(),
                        ),
                    ));
                }
            }
            _ => (),
        }
        Ok(())
    }

    fn remove<T>(selected: &mut Option<(i64, T)>, touched: &[Record]) -> CoreResult<()> {
        for key in touched {
            let [Cell::Integer(key)] = key.as_slice() else {
                return Err(INVALID);
            };
            if selected.as_ref().is_some_and(|(rowid, _)| rowid == key) {
                *selected = None;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admission_tracks_old_receipts_deletions_and_authorization() -> CoreResult<()> {
        let root = crate::store::journal::tests::Scratch::new();
        let generation = uuid::Uuid::new_v4().simple().to_string();
        let snapshot = br#"{"snapshot":true,"tables":[{"name":"workspace_projects","columns":["rowid","project_id","project_root","activated_by"],"touched":[],"rows":[[{"integer":2},{"text":"p"},{"text":"/test"},{"text":"a"}]]}],"sequences":null}"#;
        let receipt = br#"{"snapshot":false,"tables":[{"name":"workspace_requests","columns":["rowid","project_id","actor_id","request_id","operation","digest","receipt_json"],"touched":[[{"integer":5}]],"rows":[[{"integer":5},{"text":"p"},{"text":"a"},{"text":"r"},{"text":"tasks.start"},{"text":"start-digest"},{"text":"{}"}]]}],"sequences":null}"#;
        let remove = br#"{"snapshot":false,"tables":[{"name":"workspace_requests","columns":["rowid","project_id","actor_id","request_id","operation","digest","receipt_json"],"touched":[[{"integer":5}]],"rows":[]}],"sequences":null}"#;
        let rebind = br#"{"snapshot":false,"tables":[{"name":"workspace_projects","columns":["rowid","project_id","project_root","activated_by"],"touched":[[{"integer":2}]],"rows":[[{"integer":2},{"text":"p"},{"text":"/test"},{"text":"other"}]]}],"sequences":null}"#;
        let mut cursor = log::create(&root.0, &generation, snapshot)?;
        let mut reader = DraftReader::default();
        let mut read = |request| reader.read(&root.0, &generation, "/test", "/test", request);

        assert_eq!(read(("p", "a", "r"))?, None);
        log::append(&root.0, &generation, &mut cursor, receipt)?;
        let expected = Some(("start-digest".into(), "{}".into()));
        assert_eq!(read(("p", "a", "r"))?, expected);
        assert_eq!(read(("p", "a", "new"))?, None);
        assert_eq!(read(("p", "a", "r"))?, expected);
        log::append(&root.0, &generation, &mut cursor, remove)?;
        assert_eq!(read(("p", "a", "r"))?, None);
        log::append(&root.0, &generation, &mut cursor, rebind)?;
        assert!(matches!(
            read(("p", "a", "r")),
            Err(CoreError::Refused("unauthorized"))
        ));
        assert_eq!(read(("p", "other", "r"))?, None);
        Ok(())
    }
}
