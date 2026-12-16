//! Draft metadata and its exact delivery receipt commit in one file-state delta.
use super::{
    binding::Binding, column, receipt_write::table, scan::scan_generation_through, scan_changes,
    Batch, Cell, Change,
};
use crate::{
    error::refuse,
    store::{
        documents::Draft,
        file_state::{generation, log},
        locks,
    },
    CoreError, CoreResult, OpenMode, Store,
};
use serde::de::DeserializeOwned;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    time::{Duration, Instant},
};

const INVALID: CoreError = CoreError::Refused("unsupported_storage");
const OPERATION: &str = "create_draft";

type DeliveryKey = (String, String, String);

fn indexed_operation(operation: &str) -> bool {
    matches!(operation, OPERATION | "publish_runtime_pipeline")
}

fn field<'a>(columns: &[String], row: &'a [Cell], name: &str) -> CoreResult<&'a Cell> {
    column(columns, name)
        .and_then(|i| row.get(i))
        .ok_or(INVALID)
}

#[derive(Default)]
struct CreationRows {
    deliveries: BTreeMap<i64, Option<DeliveryKey>>,
    receipts: HashMap<DeliveryKey, (i64, String)>,
    drafts: BTreeMap<i64, String>,
    draft_ids: BTreeSet<String>,
    revisions: BTreeSet<i64>,
    source_rows: HashMap<i64, (String, i64)>,
    sources: HashMap<String, BTreeSet<i64>>,
}

#[derive(Default)]
pub(in crate::store::file_state) struct DraftCreationReader {
    generation: String,
    cursor: log::Cursor,
    binding: Binding,
    rows: CreationRows,
}

impl CreationRows {
    fn insert(&mut self, table: &str, columns: &[String], row: &[Cell]) -> CoreResult<()> {
        let integer = |name| match field(columns, row, name)? {
            Cell::Integer(value) => Ok(*value),
            _ => Err(INVALID),
        };
        let text = |name| match field(columns, row, name)? {
            Cell::Text(value) => Ok(value.clone()),
            _ => Err(INVALID),
        };
        let duplicate = match table {
            "deliveries" => {
                let operation = text("operation")?;
                let rowid = integer("rowid")?;
                let key = if indexed_operation(&operation) {
                    let key = (text("scope")?, operation, text("delivery_key")?);
                    if self
                        .receipts
                        .insert(key.clone(), (rowid, text("digest")?))
                        .is_some()
                    {
                        return Err(INVALID);
                    }
                    Some(key)
                } else {
                    None
                };
                self.deliveries.insert(rowid, key).is_some()
            }
            "drafts" => {
                let id = text("id")?;
                let duplicate = !self.draft_ids.insert(id.clone());
                self.drafts.insert(integer("rowid")?, id).is_some() || duplicate
            }
            "draft_revisions" => !self.revisions.insert(integer("rowid")?),
            "source_revisions" => {
                let task = text("task_id")?;
                let revision = integer("revision")?;
                let duplicate = !self
                    .sources
                    .entry(task.clone())
                    .or_default()
                    .insert(revision);
                self.source_rows
                    .insert(integer("rowid")?, (task, revision))
                    .is_some()
                    || duplicate
            }
            _ => false,
        };
        if duplicate {
            return Err(INVALID);
        }
        Ok(())
    }

    fn remove(&mut self, table: &str, keys: &[Vec<Cell>]) -> CoreResult<()> {
        if !matches!(
            table,
            "deliveries" | "drafts" | "draft_revisions" | "source_revisions"
        ) {
            return Ok(());
        }
        for key in keys {
            let [Cell::Integer(key)] = key.as_slice() else {
                return Err(INVALID);
            };
            match table {
                "deliveries" => {
                    if let Some(Some(key)) = self.deliveries.remove(key) {
                        self.receipts.remove(&key).ok_or(INVALID)?;
                    }
                }
                "drafts" => {
                    if let Some(id) = self.drafts.remove(key) {
                        self.draft_ids.remove(&id);
                    }
                }
                "draft_revisions" => {
                    self.revisions.remove(key);
                }
                "source_revisions" => {
                    if let Some((task, revision)) = self.source_rows.remove(key) {
                        let revisions = self.sources.get_mut(&task).ok_or(INVALID)?;
                        revisions.remove(&revision);
                        if revisions.is_empty() {
                            self.sources.remove(&task);
                        }
                    }
                }
                _ => unreachable!(),
            }
        }
        Ok(())
    }
}

impl DraftCreationReader {
    fn refresh(&mut self, directory: &Path, id: &str, root: &str) -> CoreResult<()> {
        if self.generation != id {
            *self = Self::default();
            self.generation = id.into();
        }
        let mut binding_dirty = false;
        let next = scan_changes(directory, id, &self.cursor, &mut self.binding, |change| {
            match change {
                Change::Reset => {
                    binding_dirty = true;
                    self.rows = CreationRows::default();
                }
                Change::Row {
                    table,
                    columns,
                    row,
                } => self.rows.insert(table, columns, row)?,
                Change::Delta {
                    table,
                    columns,
                    touched,
                    rows,
                } => {
                    binding_dirty |= matches!(table, "tasks" | "workspace_checkout_roots")
                        && (!touched.is_empty() || !rows.is_empty());
                    self.rows.remove(table, touched)?;
                    for row in rows {
                        self.rows.insert(table, columns, row)?;
                    }
                }
                _ => {}
            }
            Ok(())
        })?;
        if binding_dirty {
            self.binding.validate(root)?;
        }
        if let Some(next) = next {
            self.cursor.advance(next);
        } else if self.cursor.position().0 == 0 {
            return refuse("file_state_log_corrupt");
        }
        Ok(())
    }

    fn delivery<T: DeserializeOwned>(
        &self,
        directory: &Path,
        root: &str,
        scope: &str,
        operation: &str,
        key: &str,
        digest: &str,
    ) -> CoreResult<Option<T>> {
        let Some((id, old_digest)) =
            self.rows
                .receipts
                .get(&(scope.into(), operation.into(), key.into()))
        else {
            return Ok(None);
        };
        if old_digest != digest {
            return refuse("delivery_conflict");
        }
        let select = |columns: &[String], row: &[Cell]| {
            if field(columns, row, "rowid")? != &Cell::Integer(*id) {
                return Ok(None);
            }
            for (name, expected) in [
                ("scope", scope),
                ("operation", operation),
                ("delivery_key", key),
                ("digest", digest),
            ] {
                if !matches!(field(columns, row, name)?, Cell::Text(value) if value == expected) {
                    return Ok(None);
                }
            }
            let Cell::Text(response) = field(columns, row, "response")? else {
                return Err(INVALID);
            };
            Ok(Some(response.clone()))
        };
        let mut result = None;
        scan_generation_through(directory, &self.generation, root, &self.cursor, |change| {
            match change {
                Change::Reset => result = None,
                Change::Row {
                    table: "deliveries",
                    columns,
                    row,
                } => {
                    if let Some(value) = select(columns, row)? {
                        result = Some(value);
                    }
                }
                Change::Delta {
                    table: "deliveries",
                    columns,
                    touched,
                    rows,
                } => {
                    if touched
                        .iter()
                        .any(|key| key.as_slice() == [Cell::Integer(*id)])
                    {
                        result = None;
                    }
                    for row in rows {
                        if let Some(value) = select(columns, row)? {
                            result = Some(value);
                        }
                    }
                }
                _ => {}
            }
            Ok(())
        })?;
        Ok(Some(serde_json::from_str(&result.ok_or(INVALID)?)?))
    }
}

pub(in crate::store) struct DraftCreation<'a> {
    pub task: &'a str,
    pub owner: &'a str,
    pub template: &'a str,
    pub scope: &'a str,
    pub key: &'a str,
    pub hash: &'a str,
    pub draft: &'a Draft,
}

enum Creation {
    Replay(Draft),
    Prepare(log::Cursor, CreationKeys),
}

struct CreationKeys {
    delivery: i64,
    draft: i64,
    revision: i64,
    source: i64,
}

fn next_rowid(max: Option<&i64>) -> CoreResult<i64> {
    max.copied().unwrap_or(0).checked_add(1).ok_or(INVALID)
}

impl DraftCreation<'_> {
    fn prepare(
        &self,
        reader: &DraftCreationReader,
        directory: &Path,
        root: &str,
    ) -> CoreResult<Creation> {
        if !reader.binding.contains_task(self.task) {
            return refuse("task_not_bound");
        }
        let rows = &reader.rows;
        if let Some(draft) =
            reader.delivery(directory, root, self.scope, OPERATION, self.key, self.hash)?
        {
            return Ok(Creation::Replay(draft));
        }
        if rows.draft_ids.contains(&self.draft.draft_id) {
            return refuse("draft_conflict");
        }
        Ok(Creation::Prepare(
            reader.cursor.clone(),
            CreationKeys {
                delivery: next_rowid(rows.deliveries.last_key_value().map(|(key, _)| key))?,
                draft: next_rowid(rows.drafts.last_key_value().map(|(key, _)| key))?,
                revision: next_rowid(rows.revisions.last())?,
                source: rows
                    .sources
                    .get(self.task)
                    .and_then(BTreeSet::last)
                    .copied()
                    .unwrap_or(0),
            },
        ))
    }

    fn batch(&self, keys: CreationKeys, file: &fs::Metadata) -> CoreResult<Batch> {
        let text = |s: &str| Cell::Text(s.to_owned());
        let path = self
            .draft
            .draft_path
            .to_str()
            .ok_or(CoreError::Refused("invalid_draft_path"))?;
        let draft_id = &self.draft.draft_id;
        Ok(Batch {
            snapshot: false,
            sequences: None,
            tables: vec![
                table(
                    "deliveries",
                    &[
                        "rowid",
                        "scope",
                        "operation",
                        "delivery_key",
                        "digest",
                        "content_digest",
                        "response",
                    ],
                    vec![],
                    vec![vec![
                        Cell::Integer(keys.delivery),
                        text(self.scope),
                        text(OPERATION),
                        text(self.key),
                        text(self.hash),
                        text(&crate::digest(self.draft.markdown.as_bytes())),
                        text(&serde_json::to_string(self.draft)?),
                    ]],
                ),
                table(
                    "draft_revisions",
                    &["rowid", "draft_id", "source_revision"],
                    vec![],
                    vec![vec![
                        Cell::Integer(keys.revision),
                        text(draft_id),
                        Cell::Integer(keys.source),
                    ]],
                ),
                table(
                    "drafts",
                    &[
                        "rowid",
                        "id",
                        "task_id",
                        "owner_thread_id",
                        "kind",
                        "template",
                        "path",
                        "created_at",
                        "device",
                        "inode",
                        "published_report_id",
                        "published_digest",
                    ],
                    vec![],
                    vec![vec![
                        Cell::Integer(keys.draft),
                        text(draft_id),
                        text(self.task),
                        text(self.owner),
                        text(&self.draft.kind),
                        text(self.template),
                        text(path),
                        text(&crate::now()),
                        Cell::Integer(file.dev() as i64),
                        Cell::Integer(file.ino() as i64),
                        Cell::Null,
                        Cell::Null,
                    ]],
                ),
            ],
        })
    }
}

impl Store {
    fn with_draft_creation_reader<T>(
        &self,
        visit: impl FnOnce(&DraftCreationReader, &Path, &str) -> CoreResult<T>,
    ) -> CoreResult<Option<T>> {
        let Some(state) = self.file_state.as_ref() else {
            return Ok(None);
        };
        let _access = self.access()?;
        let directory = self.key.directory();
        let root = self
            .key
            .root()
            .to_str()
            .ok_or(CoreError::Refused("invalid_project"))?;
        let (shared, id) = {
            let replica = state.replica.lock().map_err(|_| INVALID)?;
            (replica.shared.clone(), generation(&replica.selector)?)
        };
        let cache = shared
            .lock()
            .map_err(|_| INVALID)?
            .as_ref()
            .map(|position| position.report_create.clone())
            .ok_or(INVALID)?;
        let mut reader = cache.lock().map_err(|_| INVALID)?;
        if let Err(error) = reader.refresh(&directory, &id, root) {
            *reader = DraftCreationReader::default();
            return Err(error);
        }
        visit(&reader, &directory, root).map(Some)
    }

    pub(in crate::store) fn file_delivery<T: DeserializeOwned>(
        &self,
        scope: &str,
        operation: &str,
        key: &str,
        digest: &str,
    ) -> CoreResult<Option<Option<T>>> {
        self.with_draft_creation_reader(|reader, directory, root| {
            if !indexed_operation(operation) {
                return Err(INVALID);
            }
            reader.delivery(directory, root, scope, operation, key, digest)
        })
    }

    /// The caller holds the publication operation lock across staging and
    /// commit, including any revalidation after a competing state write.
    pub(in crate::store) fn file_create_draft(
        &self,
        creation: DraftCreation<'_>,
    ) -> CoreResult<Draft> {
        if self.read_lane
            || matches!(
                self.mode,
                OpenMode::LiveReadOnly | OpenMode::InspectImmutable
            )
        {
            return refuse("storage_read_lane");
        }
        let _access = self.access()?;
        let path = &creation.draft.draft_path;
        let drafts = path.parent().ok_or(INVALID)?;
        let mut staged = None;
        let mut possibly_committed = false;
        let deadline = Instant::now() + self.sqlite_wait;
        let prepare = || {
            self.with_draft_creation_reader(|reader, directory, root| {
                Ok((
                    reader.generation.clone(),
                    creation.prepare(reader, directory, root)?,
                ))
            })?
            .ok_or(INVALID)
        };
        let result = (|| {
            loop {
                let (id, prepared) = prepare()?;
                let (cursor, keys) = match prepared {
                    Creation::Replay(draft) => return Ok(draft),
                    Creation::Prepare(cursor, keys) => (cursor, keys),
                };
                if staged.is_none() {
                    let mut file = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .mode(0o600)
                        .custom_flags(libc::O_NOFOLLOW)
                        .open(path)?;
                    staged = Some(file.metadata()?);
                    file.write_all(creation.draft.markdown.as_bytes())?;
                    file.sync_all()?;
                    locks::sync_directory(drafts)?;
                }
                let file = staged.as_ref().ok_or(INVALID)?;
                let current = path.symlink_metadata()?;
                if (current.dev(), current.ino()) != (file.dev(), file.ino()) {
                    return refuse("draft_conflict");
                }
                let batch = creation.batch(keys, file)?;
                match self.publish_file_change(&id, &cursor, &batch) {
                    Ok(true) => {
                        possibly_committed = true;
                        return Ok(creation.draft.clone());
                    }
                    Ok(false) => {}
                    Err(error) => {
                        // The head rename may have succeeded before the error.
                        // Keep the file unless a fresh read confirms absence.
                        possibly_committed = !matches!(prepare(), Ok((_, Creation::Prepare(..))));
                        return Err(error);
                    }
                }
                if Instant::now() >= deadline {
                    return refuse("busy");
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        })();
        if let Some(file) = staged.filter(|_| !possibly_committed) {
            let current = path.symlink_metadata()?;
            if (current.dev(), current.ino()) == (file.dev(), file.ino()) {
                fs::remove_file(path)?;
                locks::sync_directory(drafts)?;
            }
        }
        result
    }
}
