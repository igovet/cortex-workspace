//! Commit a physically staged report edition against the same verified prefix
//! that supplied its prior edition, revision, receipt and allocation keys.

use super::{column, draft_keys::DraftKeys, receipt_write::table, Batch, Cell, Change, Record};
use crate::{
    error::refuse,
    store::{
        documents::{Publication, Published},
        file_state::generation,
    },
    CoreError, CoreResult, OpenMode, Store,
};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

const INVALID: CoreError = CoreError::Refused("unsupported_storage");
const DRAFT_COLUMNS: &[&str] = &[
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
];

struct Edition<'a, 'meta> {
    task: &'a str,
    kind: &'a str,
    published: &'a Published,
    meta: &'a Publication<'meta>,
    previous: Option<&'a str>,
    draft: Option<(&'a str, &'a str, &'a str)>,
    scope: &'a str,
    op: &'a str,
    key: &'a str,
    hash: &'a str,
    content: &'a str,
}

#[derive(Default)]
struct Prior {
    // All row IDs are kept for the tables that need global allocation.
    // The value is retained only for rows that can affect this publication.
    tables: BTreeMap<&'static str, BTreeMap<i64, Record>>,
}

impl Prior {
    fn insert(
        &mut self,
        edition: &Edition<'_, '_>,
        name: &'static str,
        columns: &[String],
        row: &[Cell],
    ) -> CoreResult<()> {
        let field = |name| {
            column(columns, name)
                .and_then(|index| row.get(index))
                .ok_or(INVALID)
        };
        let rowid_column = match name {
            "editions" | "task_changes" => "sequence",
            _ => "rowid",
        };
        let Cell::Integer(rowid) = field(rowid_column)? else {
            return Err(INVALID);
        };
        let matches = |name, expected: &str| match field(name)? {
            Cell::Text(value) => Ok(value == expected),
            _ => Err(INVALID),
        };
        let fields: &[&str] = match name {
            "tasks" if matches("id", edition.task)? => &["id"],
            "reports"
                if matches("id", &edition.published.report_id)?
                    || (edition.kind == "pipeline"
                        && matches("task_id", edition.task)?
                        && matches("kind", "pipeline")?) =>
            {
                &["id", "task_id", "kind", "filename"]
            }
            "deliveries"
                if matches("scope", edition.scope)?
                    && matches("operation", edition.op)?
                    && matches("delivery_key", edition.key)? =>
            {
                &["digest", "content_digest", "response"]
            }
            "editions" if matches("report_id", &edition.published.report_id)? => &["digest"],
            "source_revisions" if matches("task_id", edition.task)? => &["revision"],
            "drafts" if edition.draft.is_some_and(|(id, _, _)| {
                matches!(field("id"), Ok(Cell::Text(value)) if value == id)
            }) => DRAFT_COLUMNS,
            "pending_source_deletions"
                if matches("task_id", edition.task)?
                    && edition.draft.is_some_and(|(id, _, _)| {
                        matches!(field("draft_id"), Ok(Cell::Text(value)) if value == id)
                    }) =>
            {
                &["draft_id"]
            }
            "reports" | "deliveries" | "editions" | "task_changes" | "pending_source_deletions" => &[],
            _ => return Ok(()),
        };
        let row = fields
            .iter()
            .map(|column| field(column).cloned())
            .collect::<CoreResult<Record>>()?;
        if self
            .tables
            .entry(name)
            .or_default()
            .insert(*rowid, row)
            .is_some()
        {
            return Err(INVALID);
        }
        Ok(())
    }

    fn observe(&mut self, edition: &Edition<'_, '_>, change: Change<'_>) -> CoreResult<()> {
        let relevant = |table| match table {
            "tasks" => Some("tasks"),
            "reports" => Some("reports"),
            "deliveries" => Some("deliveries"),
            "editions" => Some("editions"),
            "task_changes" => Some("task_changes"),
            "source_revisions" => Some("source_revisions"),
            "drafts" if edition.draft.is_some() => Some("drafts"),
            "pending_source_deletions" if edition.draft.is_some() => {
                Some("pending_source_deletions")
            }
            _ => None,
        };
        match change {
            Change::Reset => self.tables.clear(),
            Change::Row {
                table,
                columns,
                row,
            } => {
                if let Some(name) = relevant(table) {
                    self.insert(edition, name, columns, row)?;
                }
            }
            Change::Delta {
                table,
                columns,
                touched,
                rows,
            } => {
                if let Some(name) = relevant(table) {
                    if let Some(current) = self.tables.get_mut(name) {
                        for key in touched {
                            let [Cell::Integer(key)] = key.as_slice() else {
                                return Err(INVALID);
                            };
                            current.remove(key);
                        }
                    }
                    for row in rows {
                        self.insert(edition, name, columns, row)?;
                    }
                }
            }
            Change::Sequences(_) | Change::Activity(_) => {}
        }
        Ok(())
    }

    fn matched(&self, name: &str) -> impl DoubleEndedIterator<Item = &[Cell]> {
        self.tables
            .get(name)
            .into_iter()
            .flat_map(|rows| rows.values())
            .filter(|row| !row.is_empty())
            .map(Vec::as_slice)
    }

    fn largest(&self, name: &str) -> i64 {
        self.tables
            .get(name)
            .and_then(|rows| rows.last_key_value())
            .map_or(0, |(&key, _)| key)
    }

    fn next_rowid(&self, name: &str) -> CoreResult<i64> {
        self.largest(name).checked_add(1).ok_or(INVALID)
    }
}

fn advance_sequence(
    sequences: &mut Vec<(i64, String, i64)>,
    name: &str,
    largest: i64,
) -> CoreResult<i64> {
    let mut matching = sequences.iter_mut().filter(|(_, table, _)| table == name);
    if let Some((_, _, sequence)) = matching.next() {
        if matching.next().is_some() {
            return Err(INVALID);
        }
        *sequence = (*sequence)
            .max(largest)
            .max(0)
            .checked_add(1)
            .ok_or(INVALID)?;
        return Ok(*sequence);
    }
    let rowid = sequences
        .last()
        .map_or(0, |row| row.0)
        .checked_add(1)
        .ok_or(INVALID)?;
    let sequence = largest.max(0).checked_add(1).ok_or(INVALID)?;
    sequences.push((rowid, name.into(), sequence));
    Ok(sequence)
}

impl Edition<'_, '_> {
    fn prepare(
        &self,
        prior: &Prior,
        mut sequences: Vec<(i64, String, i64)>,
    ) -> CoreResult<Option<Batch>> {
        let text = |value: &str| Cell::Text(value.into());
        let published = self.published;
        let response = serde_json::to_string(published)?;
        let mut receipts = prior.matched("deliveries");
        if let Some([Cell::Text(digest), Cell::Text(content), Cell::Text(saved)]) = receipts.next()
        {
            if receipts.next().is_some() {
                return Err(INVALID);
            }
            if digest == self.hash && content == self.content && saved == &response {
                return Ok(None);
            }
            return refuse("delivery_conflict");
        }
        if prior.matched("tasks").count() != 1 {
            return refuse("task_not_bound");
        }
        let revision = prior.matched("source_revisions").try_fold(0, |max, row| {
            let [Cell::Integer(revision)] = row else {
                return Err(INVALID);
            };
            Ok::<_, CoreError>(max.max(*revision))
        })?;
        if self.meta.source_revision > revision {
            return refuse("invalid_source_revision");
        }
        let filename = if self.kind == "pipeline" {
            "pipeline.md".to_string()
        } else {
            format!("{}.md", published.report_id)
        };
        let mut reports = prior.matched("reports");
        match (
            self.previous,
            reports.next(),
            prior.matched("editions").next_back(),
        ) {
            (None, None, None) => {}
            (
                Some(previous),
                Some([Cell::Text(id), Cell::Text(task), Cell::Text(kind), Cell::Text(file)]),
                Some([Cell::Text(digest)]),
            ) if self.kind == "pipeline"
                && id == &published.report_id
                && task == self.task
                && kind == self.kind
                && file == &filename
                && digest == previous
                && reports.next().is_none() => {}
            _ => return refuse("file_conflict"),
        }

        let now = crate::now();
        let sequence = advance_sequence(&mut sequences, "editions", prior.largest("editions"))?;
        let change = advance_sequence(
            &mut sequences,
            "task_changes",
            prior.largest("task_changes"),
        )?;
        let size = i64::try_from(published.size_bytes)
            .map_err(|_| CoreError::Refused("document_too_large"))?;
        let mut tables = vec![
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
                    Cell::Integer(prior.next_rowid("deliveries")?),
                    text(self.scope),
                    text(self.op),
                    text(self.key),
                    text(self.hash),
                    text(self.content),
                    text(&response),
                ]],
            ),
            table(
                "editions",
                &[
                    "sequence",
                    "report_id",
                    "title",
                    "summary",
                    "author",
                    "updated_at",
                    "digest",
                    "size_bytes",
                ],
                vec![],
                vec![vec![
                    Cell::Integer(sequence),
                    text(&published.report_id),
                    text(self.meta.title),
                    text(self.meta.summary),
                    text(self.meta.author),
                    text(&now),
                    text(&published.sha256),
                    Cell::Integer(size),
                ]],
            ),
            table(
                "report_provenance",
                &["edition_sequence", "source_revision", "artifacts"],
                vec![],
                vec![vec![
                    Cell::Integer(sequence),
                    Cell::Integer(self.meta.source_revision),
                    text(&serde_json::to_string(&self.meta.artifacts)?),
                ]],
            ),
            table(
                "task_changes",
                &["sequence", "task_id", "kind", "reference", "created_at"],
                vec![],
                vec![vec![
                    Cell::Integer(change),
                    text(self.task),
                    text("report"),
                    text(&published.report_id),
                    text(&now),
                ]],
            ),
        ];
        if self.previous.is_none() {
            tables.push(table(
                "reports",
                &["rowid", "id", "task_id", "kind", "filename", "created_at"],
                vec![],
                vec![vec![
                    Cell::Integer(prior.next_rowid("reports")?),
                    text(&published.report_id),
                    text(self.task),
                    text(self.kind),
                    text(&filename),
                    text(&now),
                ]],
            ));
        }
        if let Some((id, owner, path)) = self.draft {
            let mut drafts = prior.matched("drafts");
            let Some(draft) = drafts.next() else {
                return refuse("draft_not_found");
            };
            let [rowid @ Cell::Integer(_), Cell::Text(saved_id), Cell::Text(task), Cell::Text(saved_owner), Cell::Text(kind), Cell::Text(_), Cell::Text(saved_path), Cell::Text(_), Cell::Integer(_), Cell::Integer(_), published_report, _] =
                draft
            else {
                return Err(INVALID);
            };
            if drafts.next().is_some() || saved_id != id {
                return Err(INVALID);
            }
            if task != self.task || saved_owner != owner {
                return refuse("draft_not_owned");
            }
            if !matches!(published_report, Cell::Null) {
                return refuse("draft_published");
            }
            if kind != self.kind
                || saved_path != path
                || prior.matched("pending_source_deletions").next().is_some()
            {
                return refuse("draft_conflict");
            }
            let mut draft = draft.to_vec();
            draft[10] = text(&published.report_id);
            draft[11] = text(self.content);
            tables.push(table(
                "drafts",
                DRAFT_COLUMNS,
                vec![vec![rowid.clone()]],
                vec![draft],
            ));
            tables.push(table(
                "pending_source_deletions",
                &["rowid", "task_id", "draft_id", "path", "digest"],
                vec![],
                vec![vec![
                    Cell::Integer(prior.next_rowid("pending_source_deletions")?),
                    text(self.task),
                    text(id),
                    text(path),
                    text(self.content),
                ]],
            ));
        }
        tables.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(Some(Batch {
            snapshot: false,
            tables,
            sequences: Some(sequences),
        }))
    }
}

impl Store {
    /// The caller holds the publication lock and has installed and journaled
    /// the exact Markdown. A stale prefix must be revalidated before retry.
    pub(in crate::store) fn commit_report_edition(
        &self,
        task: &str,
        kind: &str,
        published: &Published,
        meta: &Publication<'_>,
        previous: Option<&str>,
        draft: Option<(&str, &str, &str)>,
        scope: &str,
        op: &str,
        key: &str,
        hash: &str,
        content: &str,
    ) -> CoreResult<()> {
        let state = self.file_state.as_ref().ok_or(INVALID)?;
        if self.read_lane
            || matches!(
                self.mode,
                OpenMode::LiveReadOnly | OpenMode::InspectImmutable
            )
        {
            return refuse("storage_read_lane");
        }
        let _access = self.access()?;
        let root = self.key.directory();
        let checkout = self
            .key
            .root()
            .to_str()
            .ok_or(CoreError::Refused("invalid_project"))?;
        let edition = Edition {
            task,
            kind,
            published,
            meta,
            previous,
            draft,
            scope,
            op,
            key,
            hash,
            content,
        };
        let deadline = Instant::now() + self.sqlite_wait;
        let mut keys = DraftKeys::default();
        let mut prior = Prior::default();
        loop {
            let id = generation(&state.replica.lock().map_err(|_| INVALID)?.selector)?;
            keys.refresh_with(&root, &id, checkout, |change| {
                prior.observe(&edition, change)
            })?;
            let sequences = keys.sequences().clone().ok_or(INVALID)?;
            let Some(batch) = edition.prepare(&prior, sequences)? else {
                return Ok(());
            };
            if self.publish_file_change(&id, keys.cursor(), &batch)? {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return refuse("busy");
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}
