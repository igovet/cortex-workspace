//! Incremental report and catalogue reads from committed format-13 rows.

use super::super::{generation, log};
use super::{binding::Binding, column, scan_changes, Cell, Change, Record};
use crate::{error::refuse, CoreError, CoreResult, Store};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::Path,
};

const INVALID: CoreError = CoreError::Refused("unsupported_storage");

/// One committed edition of a published report and its provenance.
pub struct CommittedReport {
    pub report_id: String,
    pub task_id: String,
    pub source_attachments: String,
    pub sequence: i64,
    pub kind: String,
    pub title: String,
    pub summary: String,
    pub author: String,
    pub size_bytes: i64,
    pub source_revision: i64,
    pub artifacts_json: String,
    pub created_at: String,
    pub updated_at: String,
    pub(crate) filename: String,
    pub(crate) digest: String,
}

struct Row<'a> {
    columns: &'a [String],
    cells: &'a [Cell],
}

impl Row<'_> {
    fn field(&self, name: &str) -> CoreResult<&Cell> {
        column(self.columns, name)
            .and_then(|index| self.cells.get(index))
            .ok_or(INVALID)
    }

    fn text(&self, name: &str) -> CoreResult<&str> {
        match self.field(name)? {
            Cell::Text(value) => Ok(value),
            _ => Err(INVALID),
        }
    }

    fn integer(&self, name: &str) -> CoreResult<i64> {
        match self.field(name)? {
            Cell::Integer(value) => Ok(*value),
            _ => Err(INVALID),
        }
    }
}

struct ReportRow {
    task_id: String,
    kind: String,
    filename: String,
    created_at: String,
}

struct Edition {
    title: String,
    summary: String,
    author: String,
    updated_at: String,
    digest: String,
    size_bytes: i64,
    report_id: String,
}

type DraftMetadata = (String, String, String, String, String, Option<String>);

#[derive(Default)]
struct Reports {
    tasks: HashMap<i64, String>,
    deletions: BTreeMap<i64, (String, String, String, String)>,
    draft_images: HashMap<i64, Record>,
    draft_columns: Vec<String>,
    draft_ids: HashMap<i64, String>,
    drafts: BTreeMap<String, DraftMetadata>,
    projects: HashMap<i64, (String, String, String)>,
    report_ids: HashMap<i64, String>,
    reports: HashMap<String, ReportRow>,
    editions: BTreeMap<i64, Edition>,
    by_report: HashMap<String, BTreeSet<i64>>,
    by_task: HashMap<String, BTreeSet<i64>>,
    pipelines: HashMap<String, BTreeMap<i64, String>>,
    provenance: HashMap<i64, (i64, String)>,
    attachments: HashMap<i64, ((String, String), i64)>,
    by_source: HashMap<(String, String), BTreeMap<i64, String>>,
}

fn remove_task_edition(by_task: &mut HashMap<String, BTreeSet<i64>>, task: &str, sequence: i64) {
    if let Some(sequences) = by_task.get_mut(task) {
        sequences.remove(&sequence);
        if sequences.is_empty() {
            by_task.remove(task);
        }
    }
}

impl Reports {
    fn insert(&mut self, table: &str, row: Row<'_>, only: Option<(&str, &str)>) -> CoreResult<()> {
        if let Some((project, report)) = only {
            let include = match table {
                "workspace_projects" => row.text("project_id")? == project,
                "reports" => row.text("id")? == report,
                "editions" | "source_revisions" => row.text("report_id")? == report,
                "report_provenance" => self
                    .editions
                    .contains_key(&row.integer("edition_sequence")?),
                _ => false,
            };
            if !include {
                return Ok(());
            }
        }
        let duplicate = match table {
            "tasks" => self
                .tasks
                .insert(row.integer("rowid")?, row.text("id")?.to_owned())
                .is_some(),
            "pending_source_deletions" => self
                .deletions
                .insert(
                    row.integer("rowid")?,
                    (
                        row.text("task_id")?.into(),
                        row.text("draft_id")?.into(),
                        row.text("path")?.into(),
                        row.text("digest")?.into(),
                    ),
                )
                .is_some(),
            "drafts" => {
                let id = row.text("id")?.to_owned();
                let published = match row.field("published_report_id")? {
                    Cell::Null => None,
                    Cell::Text(value) => Some(value.clone()),
                    _ => return Err(INVALID),
                };
                let metadata = (
                    row.text("task_id")?.into(),
                    row.text("owner_thread_id")?.into(),
                    row.text("path")?.into(),
                    row.text("kind")?.into(),
                    row.text("template")?.into(),
                    published,
                );
                if metadata.5.is_none() {
                    if self.draft_columns.is_empty() {
                        self.draft_columns = row.columns.to_vec();
                    } else if self.draft_columns != row.columns {
                        return Err(INVALID);
                    }
                    self.draft_images
                        .insert(row.integer("rowid")?, row.cells.to_vec());
                }
                self.draft_ids
                    .insert(row.integer("rowid")?, id.clone())
                    .is_some()
                    || self.drafts.insert(id, metadata).is_some()
            }
            "workspace_projects" => self
                .projects
                .insert(
                    row.integer("rowid")?,
                    (
                        row.text("project_id")?.into(),
                        row.text("project_root")?.into(),
                        row.text("activated_by")?.into(),
                    ),
                )
                .is_some(),
            "reports" => {
                let id = row.text("id")?;
                let record = ReportRow {
                    task_id: row.text("task_id")?.into(),
                    kind: row.text("kind")?.into(),
                    filename: row.text("filename")?.into(),
                    created_at: row.text("created_at")?.into(),
                };
                let rowid = row.integer("rowid")?;
                if record.kind == "pipeline" {
                    self.pipelines
                        .entry(record.task_id.clone())
                        .or_default()
                        .insert(rowid, id.into());
                }
                if let Some(editions) = self.by_report.get(id) {
                    self.by_task
                        .entry(record.task_id.clone())
                        .or_default()
                        .extend(editions);
                }
                self.report_ids.insert(rowid, id.into()).is_some()
                    | self.reports.insert(id.into(), record).is_some()
            }
            "editions" => {
                let sequence = row.integer("sequence")?;
                let report_id = row.text("report_id")?;
                let edition = Edition {
                    title: row.text("title")?.into(),
                    summary: row.text("summary")?.into(),
                    author: row.text("author")?.into(),
                    updated_at: row.text("updated_at")?.into(),
                    digest: row.text("digest")?.into(),
                    size_bytes: row.integer("size_bytes")?,
                    report_id: report_id.into(),
                };
                if let Some(report) = self.reports.get(report_id) {
                    self.by_task
                        .entry(report.task_id.clone())
                        .or_default()
                        .insert(sequence);
                }
                self.by_report
                    .entry(report_id.into())
                    .or_default()
                    .insert(sequence);
                self.editions.insert(sequence, edition).is_some()
            }
            "report_provenance" => self
                .provenance
                .insert(
                    row.integer("edition_sequence")?,
                    (
                        row.integer("source_revision")?,
                        row.text("artifacts")?.into(),
                    ),
                )
                .is_some(),
            "source_revisions" => {
                let task = row.text("task_id")?;
                let revision = row.integer("revision")?;
                let report = row.text("report_id")?;
                let source = (task.into(), report.into());
                self.by_source
                    .entry(source.clone())
                    .or_default()
                    .insert(revision, row.text("attachments")?.into());
                self.attachments
                    .insert(row.integer("rowid")?, (source, revision))
                    .is_some()
            }
            _ => false,
        };
        if duplicate {
            return Err(INVALID);
        }
        Ok(())
    }

    fn remove(&mut self, table: &str, touched: &[Record]) -> CoreResult<()> {
        if !matches!(
            table,
            "workspace_projects"
                | "tasks"
                | "pending_source_deletions"
                | "drafts"
                | "reports"
                | "editions"
                | "report_provenance"
                | "source_revisions"
        ) {
            return Ok(());
        }
        for key in touched {
            let [Cell::Integer(key)] = key.as_slice() else {
                return Err(INVALID);
            };
            match table {
                "tasks" => {
                    self.tasks.remove(key);
                }
                "pending_source_deletions" => {
                    self.deletions.remove(key);
                }
                "drafts" => {
                    self.draft_images.remove(key);
                    if let Some(id) = self.draft_ids.remove(key) {
                        self.drafts.remove(&id).ok_or(INVALID)?;
                    }
                }
                "workspace_projects" => {
                    self.projects.remove(key);
                }
                "reports" => {
                    if let Some(id) = self.report_ids.remove(key) {
                        let report = self.reports.remove(&id).ok_or(INVALID)?;
                        if report.kind == "pipeline" {
                            let pipelines =
                                self.pipelines.get_mut(&report.task_id).ok_or(INVALID)?;
                            pipelines.remove(key);
                            if pipelines.is_empty() {
                                self.pipelines.remove(&report.task_id);
                            }
                        }
                        if let Some(editions) = self.by_report.get(&id) {
                            for seq in editions {
                                remove_task_edition(&mut self.by_task, &report.task_id, *seq);
                            }
                        }
                    }
                }
                "editions" => {
                    if let Some(edition) = self.editions.remove(key) {
                        if let Some(report) = self.reports.get(&edition.report_id) {
                            remove_task_edition(&mut self.by_task, &report.task_id, *key);
                        }
                        let sequences =
                            self.by_report.get_mut(&edition.report_id).ok_or(INVALID)?;
                        sequences.remove(key);
                        if sequences.is_empty() {
                            self.by_report.remove(&edition.report_id);
                        }
                    }
                }
                "report_provenance" => {
                    self.provenance.remove(key);
                }
                "source_revisions" => {
                    if let Some((source, revision)) = self.attachments.remove(key) {
                        let rows = self.by_source.get_mut(&source).ok_or(INVALID)?;
                        rows.remove(&revision);
                        if rows.is_empty() {
                            self.by_source.remove(&source);
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn metadata(
        &self,
        id: &str,
        report: &ReportRow,
        sequence: i64,
        edition: &Edition,
    ) -> CommittedReport {
        let provenance = self.provenance.get(&sequence);
        let source = self
            .by_source
            .get(&(report.task_id.clone(), id.into()))
            .and_then(|rows| rows.last_key_value());
        CommittedReport {
            report_id: id.into(),
            task_id: report.task_id.clone(),
            kind: report.kind.clone(),
            filename: report.filename.clone(),
            created_at: report.created_at.clone(),
            title: edition.title.clone(),
            summary: edition.summary.clone(),
            author: edition.author.clone(),
            updated_at: edition.updated_at.clone(),
            digest: edition.digest.clone(),
            size_bytes: edition.size_bytes,
            source_revision: provenance.map_or(0, |row| row.0),
            artifacts_json: provenance.map_or_else(|| "[]".into(), |row| row.1.clone()),
            source_attachments: source.map_or_else(|| "[]".into(), |(_, raw)| raw.clone()),
            sequence,
        }
    }
}

#[derive(Default)]
pub(in crate::store) struct ReportReader {
    generation: String,
    cursor: log::Cursor,
    binding: Binding,
    rows: Reports,
}

impl ReportReader {
    pub(in crate::store) fn has_task(&self, task: &str) -> bool {
        self.rows.tasks.values().any(|id| id == task)
    }

    pub(in crate::store) fn committed(&self, id: &str, digest: &str, name: &str) -> bool {
        self.rows
            .reports
            .get(id)
            .is_some_and(|row| row.filename == name)
            && self
                .rows
                .by_report
                .get(id)
                .into_iter()
                .flatten()
                .any(|key| {
                    self.rows
                        .editions
                        .get(key)
                        .is_some_and(|row| row.digest == digest)
                })
    }

    pub(in crate::store) fn pending_sources(&self, task: &str) -> Vec<(String, String, String)> {
        self.rows
            .deletions
            .values()
            .filter(|row| row.0 == task)
            .map(|(_, id, path, digest)| (id.clone(), path.clone(), digest.clone()))
            .collect()
    }

    pub(in crate::store) fn pipeline_digests(&self, task: &str) -> Vec<(String, String)> {
        self.rows
            .pipelines
            .get(task)
            .into_iter()
            .flat_map(|p| p.values())
            .filter_map(|id| self.latest(id))
            .map(|edition| (edition.filename, edition.digest))
            .collect()
    }
    pub(in crate::store) fn draft(&self, id: &str) -> Option<DraftMetadata> {
        self.rows.drafts.get(id).cloned()
    }

    pub(in crate::store) fn own_drafts(
        &self,
        task: &str,
        owner: &str,
        after: &str,
        count: usize,
    ) -> Vec<String> {
        use std::ops::Bound::{Excluded, Unbounded};
        self.rows
            .drafts
            .range::<str, _>((Excluded(after), Unbounded))
            .filter(|(_, row)| row.0 == task && row.1 == owner && row.5.is_none())
            .take(count)
            .map(|(id, _)| id.clone())
            .collect()
    }

    fn refresh(
        &mut self,
        directory: &Path,
        id: &str,
        root: &str,
        only: Option<(&str, &str)>,
    ) -> CoreResult<()> {
        if self.generation != id {
            *self = Self::default();
            self.generation = id.into();
        }
        let mut binding_dirty = false;
        let next = scan_changes(directory, id, &self.cursor, &mut self.binding, |change| {
            match change {
                Change::Reset => {
                    binding_dirty = true;
                    self.rows = Reports::default();
                }
                Change::Row {
                    table,
                    columns,
                    row,
                } => self.rows.insert(
                    table,
                    Row {
                        columns,
                        cells: row,
                    },
                    only,
                )?,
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
                        self.rows.insert(
                            table,
                            Row {
                                columns,
                                cells: row,
                            },
                            only,
                        )?;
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

    pub(in crate::store) fn project_matches(
        &self,
        project: &str,
        checkout: &str,
        actor: &str,
    ) -> Option<bool> {
        self.rows
            .projects
            .values()
            .find(|row| row.0 == project)
            .map(|(_, root, activated_by)| root == checkout && activated_by == actor)
    }

    pub(in crate::store) fn related(
        &self,
        project: &str,
        checkout: &str,
        actor: &str,
        id: &str,
    ) -> CoreResult<Option<CommittedReport>> {
        match self.project_matches(project, checkout, actor) {
            None => return Ok(None),
            Some(false) => return refuse("related_not_found_or_not_linked"),
            Some(true) => {}
        }
        let Some((task, kind)) = self.target(id) else {
            return Ok(None);
        };
        if !matches!(kind, "report" | "pipeline") || !self.binding.task_is_bound(task, checkout) {
            return Ok(None);
        }
        Ok(Some(
            self.latest(id).ok_or(CoreError::Refused("not_found"))?,
        ))
    }

    pub(in crate::store) fn pipeline(&self, task: &str) -> Option<String> {
        self.rows
            .pipelines
            .get(task)?
            .last_key_value()
            .map(|(_, id)| id.clone())
    }

    pub(in crate::store) fn target(&self, id: &str) -> Option<(&str, &str)> {
        self.rows
            .reports
            .get(id)
            .map(|row| (row.task_id.as_str(), row.kind.as_str()))
    }

    pub(in crate::store) fn latest(&self, id: &str) -> Option<CommittedReport> {
        let row = self.rows.reports.get(id)?;
        let sequence = *self.rows.by_report.get(id)?.last()?;
        let edition = self.rows.editions.get(&sequence)?;
        Some(self.rows.metadata(id, row, sequence, edition))
    }

    pub(in crate::store) fn ceiling(&self, task: Option<&str>) -> i64 {
        if let Some(task) = task {
            return self
                .rows
                .by_task
                .get(task)
                .and_then(|rows| rows.last())
                .copied()
                .unwrap_or(0);
        }
        self.rows
            .editions
            .iter()
            .rev()
            .find_map(|(&seq, edition)| {
                let row = self.rows.reports.get(&edition.report_id)?;
                matches!(row.kind.as_str(), "report" | "pipeline").then_some(seq)
            })
            .unwrap_or(0)
    }

    pub(in crate::store) fn catalogue(
        &self,
        task: Option<&str>,
        high: i64,
        before: i64,
        count: usize,
        immutable_only: bool,
    ) -> Vec<(CommittedReport, String)> {
        let end = high.min(before.saturating_sub(1));
        let select = |seq: i64, edition: &Edition| {
            let id = &edition.report_id;
            let row = self.rows.reports.get(id)?;
            if !matches!(row.kind.as_str(), "report" | "pipeline")
                || (immutable_only && row.kind != "report")
                || self.rows.by_report.get(id)?.range(..=high).next_back() != Some(&seq)
            {
                return None;
            }
            let latest = *self.rows.by_report.get(id)?.last()?;
            Some((
                self.rows.metadata(id, row, seq, edition),
                self.rows.editions.get(&latest)?.updated_at.clone(),
            ))
        };
        match task {
            Some(task) => self
                .rows
                .by_task
                .get(task)
                .into_iter()
                .flat_map(|rows| rows.range(..=end).rev())
                .filter_map(|&seq| select(seq, self.rows.editions.get(&seq)?))
                .take(count)
                .collect(),
            None => self
                .rows
                .editions
                .range(..=end)
                .rev()
                .filter_map(|(&seq, edition)| select(seq, edition))
                .take(count)
                .collect(),
        }
    }
}

impl Store {
    // The publication lock serializes changes to these exact paths. Retry
    // only a stale prefix, never an uncertain publication.
    fn publish_report_metadata(
        &self,
        prepare: impl Fn(&Reports) -> CoreResult<Option<super::TableRows>>,
    ) -> CoreResult<bool> {
        if self.file_state.is_none() {
            return Ok(false);
        }
        let _access = self.access()?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let (id, cursor, table) = self
                .file_reports(|reader| {
                    Ok((
                        reader.generation.clone(),
                        reader.cursor.clone(),
                        prepare(&reader.rows)?,
                    ))
                })?
                .ok_or(INVALID)?;
            let Some(table) = table else { return Ok(true) };
            let batch = super::Batch {
                snapshot: false,
                tables: vec![table],
                sequences: None,
            };
            if self.publish_file_change(&id, &cursor, &batch)? {
                return Ok(true);
            }
            if std::time::Instant::now() >= deadline {
                return refuse("busy");
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    pub(in crate::store) fn update_draft_inode(
        &self,
        task: &str,
        owner: &str,
        id: &str,
        path: &Path,
        device: i64,
        inode: i64,
    ) -> CoreResult<bool> {
        self.publish_report_metadata(|rows| {
            let metadata = rows
                .drafts
                .get(id)
                .ok_or(CoreError::Refused("draft_not_found"))?;
            if metadata.0 != task || metadata.1 != owner || Path::new(&metadata.2) != path {
                return refuse("draft_not_owned");
            }
            if metadata.5.is_some() {
                return refuse("draft_published");
            }
            let key = *rows
                .draft_ids
                .iter()
                .find(|(_, value)| value.as_str() == id)
                .ok_or(INVALID)?
                .0;
            let mut image = rows.draft_images.get(&key).ok_or(INVALID)?.clone();
            for (name, value) in [("device", device), ("inode", inode)] {
                let i = column(&rows.draft_columns, name).ok_or(INVALID)?;
                *image.get_mut(i).ok_or(INVALID)? = Cell::Integer(value);
            }
            Ok(Some(super::TableRows {
                name: "drafts".into(),
                columns: rows.draft_columns.clone(),
                touched: vec![vec![Cell::Integer(key)]],
                rows: vec![image],
            }))
        })
    }

    pub(in crate::store) fn finish_source_delete(
        &self,
        task: &str,
        id: &str,
        path: &Path,
        digest: &str,
    ) -> CoreResult<bool> {
        self.publish_report_metadata(|rows| {
            let Some((key, row)) = rows
                .deletions
                .iter()
                .find(|(_, row)| row.0 == task && row.1 == id)
            else {
                return Ok(None);
            };
            if Path::new(&row.2) != path || row.3 != digest {
                return refuse("draft_conflict");
            }
            Ok(Some(super::receipt_write::table(
                "pending_source_deletions",
                &["rowid", "task_id", "draft_id", "path", "digest"],
                vec![vec![Cell::Integer(*key)]],
                vec![],
            )))
        })
    }
    pub(in crate::store) fn file_reports<T>(
        &self,
        visit: impl FnOnce(&ReportReader) -> CoreResult<T>,
    ) -> CoreResult<Option<T>> {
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
        let root = self
            .key
            .root()
            .to_str()
            .ok_or(CoreError::Refused("invalid_project"))?;
        let cache = shared
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?
            .as_ref()
            .map(|position| position.report.clone())
            .ok_or(CoreError::Refused("storage_unavailable"))?;
        let mut cache = cache
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?;
        let reader = cache.get_or_insert_with(ReportReader::default);
        if let Err(error) = reader.refresh(&self.key.directory(), &id, root, None) {
            *cache = None;
            return Err(error);
        }
        visit(reader).map(Some)
    }
}

pub(in crate::store) fn materialized_report(
    directory: &Path,
    generation: &str,
    logical_root: &str,
    checkout: &str,
    project_id: &str,
    actor: &str,
    report_id: &str,
) -> CoreResult<Option<CommittedReport>> {
    let mut reader = ReportReader::default();
    reader.refresh(
        directory,
        generation,
        logical_root,
        Some((project_id, report_id)),
    )?;
    reader.related(project_id, checkout, actor, report_id)
}
