//! Poll committed Workspace invalidation metadata without refreshing the SQL projection.
use super::{binding::Binding, column, scan_changes, Cell, Change, Record, TableRows};
use crate::{
    error::refuse,
    store::{
        file_state::{activity::Activity, generation, log},
        outbox,
    },
    CoreError, CoreResult, Store,
};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::Path,
};

const INVALID: CoreError = CoreError::Refused("unsupported_storage");

pub(crate) type Notification = (i64, String, String);
pub(super) type NotificationWindow = (i64, Vec<Notification>);
type ProjectVersions = (i64, Vec<(String, i64)>);

pub(super) struct RuntimeInvalidation {
    pub project: String,
    pub task: String,
    pub execution: String,
    pub task_version: i64,
    pub execution_version: i64,
}

impl Store {
    /// An error cannot prove that the scheduler lease is safe to release.
    pub(in crate::store) fn all_runtime_tasks_finished(&self) -> CoreResult<bool> {
        if let Some(idle) = self.with_notification_rows(|rows, _| Ok(rows.unfinished.is_empty()))? {
            return Ok(idle);
        }
        self.read(|db| {
            Ok(db.query_row(
                "SELECT NOT EXISTS(SELECT 1 FROM runtime_tasks WHERE state NOT IN ('COMPLETED','CANCELLED','FAILED'))",
                [],
                |r| r.get(0),
            )?)
        })
    }

    /// Resolve the target for the admission fence only. The prompt writer
    /// separately authenticates its actor, checkout, execution and epoch.
    pub(in crate::store) fn prompt_target(&self, execution: &str) -> CoreResult<Option<String>> {
        if let Some(target) = self.with_notification_rows(|rows, _| {
            let mut matching = rows
                .executions
                .values
                .values()
                .filter(|row| row.id == execution);
            let target = matching.next().map(|row| row.runtime_task.clone());
            if matching.next().is_some() {
                return Err(INVALID);
            }
            Ok(target)
        })? {
            return Ok(target);
        }
        use rusqlite::OptionalExtension;
        self.read(|db| {
            Ok(db
                .query_row(
                    "SELECT runtime_task_id FROM workspace_executions WHERE execution_id=?",
                    [execution],
                    |row| row.get(0),
                )
                .optional()?)
        })
    }

    /// Read a contiguous notification window from one file-state commit.
    /// Format 12 callers use the authoritative SQLite tables.
    pub(crate) fn file_notifications(
        &self,
        project: &str,
        actor: &str,
        after: i64,
    ) -> CoreResult<Option<NotificationWindow>> {
        self.with_notification_rows(|rows, checkout| rows.window(project, actor, checkout, after))
    }

    /// Seed the event stream and all task versions at the same committed head.
    /// The board page limit does not apply to the stream's version map.
    pub(crate) fn file_project_versions(
        &self,
        project: &str,
        actor: &str,
    ) -> CoreResult<Option<ProjectVersions>> {
        self.with_notification_rows(|rows, checkout| {
            let binding = rows
                .projects
                .values
                .get(project)
                .ok_or(CoreError::Refused("project_inactive"))?;
            if binding.actor != actor || binding.checkout != checkout {
                return refuse("unauthorized");
            }
            let high = rows
                .watermarks
                .values
                .get(project)
                .map_or(0, |row| row.high);
            let versions = rows
                .tasks
                .values
                .iter()
                .filter(|(_, row)| row.project == project)
                .map(|(id, row)| (id.clone(), row.version))
                .collect();
            Ok((high, versions))
        })
    }

    fn with_notification_rows<T>(
        &self,
        read: impl FnOnce(&Rows, &str) -> CoreResult<T>,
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
        let mut reader = shared
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?
            .as_mut()
            .and_then(|pos| pos.notifications.take())
            .unwrap_or_default();
        let root = self
            .key
            .root()
            .to_str()
            .ok_or(CoreError::Refused("invalid_project"))?;
        let checkout = self.key.checkout_root().to_str().unwrap_or("");
        reader.refresh(&self.key.directory(), &id, root)?;
        let result = read(&reader.rows, checkout);
        if let Some(position) = shared
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?
            .as_mut()
            .filter(|pos| pos.id == id && pos.notifications.is_none())
        {
            position.notifications = Some(reader);
        }
        result.map(Some)
    }
}

#[derive(Default)]
pub(in crate::store::file_state) struct NotificationReader {
    generation: String,
    binding: Binding,
    cursor: log::Cursor,
    rows: Rows,
}

impl NotificationReader {
    pub(super) fn board_window(
        &self,
        project: &str,
        actor: &str,
        checkout: &str,
        after: i64,
    ) -> CoreResult<NotificationWindow> {
        self.rows.window(project, actor, checkout, after)
    }
    pub(super) fn execution_task(&self, execution: &str) -> Option<(&str, &str)> {
        let binding = self.rows.executions.values.values().find(|row| row.id == execution)?;
        Some((&binding.runtime_task, &binding.task))
    }

    pub(super) fn runtime_invalidation(
        &self,
        runtime_task: &str,
    ) -> CoreResult<Option<RuntimeInvalidation>> {
        let mut matches = self
            .rows
            .executions
            .values
            .values()
            .filter(|execution| execution.runtime_task == runtime_task);
        let Some(execution) = matches.next() else {
            return Ok(None);
        };
        if matches.next().is_some() {
            return Err(INVALID);
        }
        let task = self.rows.tasks.values.get(&execution.task).ok_or(INVALID)?;
        Ok(Some(RuntimeInvalidation {
            project: task.project.clone(),
            task: execution.task.clone(),
            execution: execution.id.clone(),
            task_version: task.version,
            execution_version: execution.version,
        }))
    }

    pub(in crate::store::file_state) fn refresh(
        &mut self,
        root: &Path,
        id: &str,
        project_root: &str,
    ) -> CoreResult<()> {
        if self.generation != id {
            *self = Self::default();
            self.generation = id.to_owned();
        }
        let scanned = scan_changes(root, id, &self.cursor, &mut self.binding, |change| {
            self.rows.observe(change)
        });
        if let Some(next) = scanned? {
            self.binding.validate(project_root)?;
            self.cursor.advance(next);
        } else if self.cursor.position().0 == 0 {
            return refuse("file_state_log_corrupt");
        }
        Ok(())
    }

    pub(super) fn observe(&mut self, change: Change<'_>) -> CoreResult<()> {
        self.rows.observe(change)
    }

    pub(super) fn history_position(
        &self,
        project: &str,
        actor: &str,
        checkout: &str,
    ) -> CoreResult<(i64, i64, i64)> {
        let binding = self
            .rows
            .projects
            .values
            .get(project)
            .ok_or(CoreError::Refused("project_inactive"))?;
        if binding.actor != actor || binding.checkout != checkout {
            return refuse("unauthorized");
        }
        let (high, floor) = self
            .rows
            .watermarks
            .values
            .get(project)
            .map_or((0, 0), |state| (state.high, state.floor));
        Ok((binding.version, high, floor))
    }

    pub(super) fn history_binding(
        &self,
        project: &str,
        task: &str,
    ) -> CoreResult<super::history_read::HistoryBinding<'_>> {
        let workspace_task = self
            .rows
            .tasks
            .values
            .get(task)
            .filter(|row| row.project == project)
            .ok_or(CoreError::Refused("not_found"))?;
        let mut executions = self.rows.executions.values.iter().filter(|(_, execution)| {
            execution.task == task
                && workspace_task
                    .execution
                    .as_ref()
                    .is_none_or(|id| *id == execution.id)
        });
        let (session, execution) = executions.next().ok_or(CoreError::Refused("not_found"))?;
        if executions.next().is_some() {
            return refuse("native_execution_binding_invalid");
        }
        Ok(super::history_read::HistoryBinding {
            session,
            runtime: &execution.runtime_task,
            execution: &execution.id,
            execution_version: execution.version,
            owner_epoch: execution.owner_epoch,
            exact: workspace_task.execution.is_some(),
        })
    }

    pub(super) fn history_sessions<'a>(
        &'a self,
        runtime: &'a str,
    ) -> impl Iterator<Item = &'a str> {
        self.rows
            .executions
            .values
            .iter()
            .filter(move |(_, execution)| execution.runtime_task == runtime)
            .map(|(session, _)| session.as_str())
    }

    pub(super) fn project_version(&self, project: &str) -> CoreResult<i64> {
        self.rows
            .projects
            .values
            .get(project)
            .map(|p| p.version)
            .ok_or(INVALID)
    }
    pub(super) fn task_project(&self, task: &str) -> Option<&str> {
        self.rows
            .tasks
            .values
            .get(task)
            .map(|row| row.project.as_str())
    }

    pub(super) fn task_projects(&self) -> impl Iterator<Item = (&str, &str)> {
        self.rows
            .tasks
            .values
            .iter()
            .map(|(id, row)| (id.as_str(), row.project.as_str()))
    }

    pub(super) fn board_task_bindings<'a>(
        &'a self,
        project: &'a str,
    ) -> impl Iterator<Item = (&'a str, &'a str)> {
        self.rows
            .executions
            .values
            .values()
            .filter_map(move |execution| {
                let task = self.rows.tasks.values.get(&execution.task)?;
                (task.project == project
                    && task.execution.as_deref() == Some(execution.id.as_str()))
                .then_some((execution.runtime_task.as_str(), execution.task.as_str()))
            })
    }

    pub(super) fn board_anchor(
        &self,
        project: &str,
        actor: &str,
        checkout: &str,
        only: Option<&str>,
        page: Option<(i64, usize)>,
        changes: Option<&HashSet<&str>>,
    ) -> CoreResult<(i64, i64, Vec<(i64, String, i64, Option<String>)>)> {
        let binding = self
            .rows
            .projects
            .values
            .get(project)
            .ok_or(CoreError::Refused("project_inactive"))?;
        if binding.actor != actor || binding.checkout != checkout {
            return refuse("unauthorized");
        }
        let mut tasks = Vec::new();
        let (after, limit) = page.unwrap_or((0, usize::MAX));
        for (&sequence, id) in self
            .rows
            .tasks
            .keys
            .range((std::ops::Bound::Excluded(after), std::ops::Bound::Unbounded))
        {
            if tasks.len() == limit {
                break;
            }
            if only.is_some_and(|target| target != id)
                || changes.is_some_and(|ids| !ids.contains(id.as_str()))
            {
                continue;
            }
            let task = self.rows.tasks.values.get(id).ok_or(INVALID)?;
            if task.project == project {
                if tasks.len() == 1000 && page.is_none() && changes.is_none() {
                    return refuse("board_too_large");
                }
                tasks.push((sequence, id.clone(), task.version, task.execution.clone()));
            }
        }
        let high = self
            .rows
            .watermarks
            .values
            .get(project)
            .map_or(0, |row| row.high);
        Ok((binding.version, high, tasks))
    }
    pub(in crate::store::file_state) fn cursor(&self) -> &log::Cursor {
        &self.cursor
    }

    /// Stage explicit notifications against the head held by the file writer.
    /// Keep the reader at the committed head until the delta is published.
    pub(super) fn draft_outbox(
        &self,
        project: &str,
        events: &[(&str, &str, i64)],
    ) -> CoreResult<Vec<TableRows>> {
        if events.is_empty() {
            return Ok(Vec::new());
        }
        let (state_key, mut seq) = match self.rows.watermarks.values.get(project) {
            Some(state) => (state.key, state.high),
            None => (next_rowid(&self.rows.watermarks.keys)?, 0),
        };
        let mut key = self
            .rows
            .entry_keys
            .last_key_value()
            .map_or(0, |(&key, _)| key);
        let mut rows = Vec::with_capacity(events.len());
        for &(entity, kind, version) in events {
            outbox::validate_explicit(kind, version)?;
            if !outbox::valid_id(project) || !outbox::valid_id(entity) {
                return refuse("outbox_append_failed");
            }
            seq = next_version(seq)?;
            key = key.checked_add(1).ok_or(INVALID)?;
            let (event, at, digest) = outbox::metadata(project, entity, kind, version, None)?;
            rows.push(vec![
                Cell::Integer(key),
                Cell::Text(project.to_owned()),
                Cell::Integer(seq),
                Cell::Text(event),
                Cell::Text(entity.to_owned()),
                Cell::Text(kind.to_owned()),
                Cell::Integer(version),
                Cell::Text(at),
                Cell::Text(digest),
            ]);
        }
        let floor = outbox::retention_floor(seq);
        // A sufficiently large batch can prune some of its own rows. Only the
        // old rows require deletions and only surviving new rows are published.
        rows.drain(..events.len().saturating_sub(outbox::RETENTION as usize));
        let mut touched: Vec<_> = self
            .rows
            .entries
            .get(project)
            .into_iter()
            .flat_map(|entries| entries.range(..=floor).map(|(_, entry)| entry.key))
            .collect();
        touched.sort_unstable();
        Ok(vec![
            TableRows {
                name: "workspace_outbox".to_owned(),
                columns: [
                    "rowid",
                    "project_id",
                    "sequence",
                    "event_id",
                    "entity_id",
                    "kind",
                    "entity_version",
                    "recorded_at",
                    "payload_digest",
                ]
                .into_iter()
                .map(str::to_owned)
                .collect(),
                touched: touched
                    .into_iter()
                    .map(|key| vec![Cell::Integer(key)])
                    .collect(),
                rows,
            },
            TableRows {
                name: "workspace_outbox_state".to_owned(),
                columns: ["rowid", "project_id", "high_watermark", "retained_floor"]
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
                touched: vec![vec![Cell::Integer(state_key)]],
                rows: vec![vec![
                    Cell::Integer(state_key),
                    Cell::Text(project.to_owned()),
                    Cell::Integer(seq),
                    Cell::Integer(floor),
                ]],
            },
        ]
        .into_iter()
        .map(TableRows::canonical)
        .collect())
    }
}

struct Fields<'a>(&'a [String], &'a [Cell]);

impl Fields<'_> {
    fn get(&self, name: &str) -> CoreResult<&Cell> {
        column(self.0, name)
            .and_then(|i| self.1.get(i))
            .ok_or(INVALID)
    }

    fn text(&self, name: &str) -> CoreResult<&str> {
        match self.get(name)? {
            Cell::Text(value) => Ok(value),
            _ => Err(INVALID),
        }
    }

    fn integer(&self, name: &str) -> CoreResult<i64> {
        match self.get(name)? {
            Cell::Integer(value) => Ok(*value),
            _ => Err(INVALID),
        }
    }
}

struct Keyed<T> {
    keys: BTreeMap<i64, String>,
    values: HashMap<String, T>,
}

impl<T> Default for Keyed<T> {
    fn default() -> Self {
        Self {
            keys: BTreeMap::new(),
            values: HashMap::new(),
        }
    }
}

impl<T> Keyed<T> {
    fn insert(&mut self, key: i64, id: &str, value: T) -> CoreResult<()> {
        if self.keys.insert(key, id.to_owned()).is_some()
            || self.values.insert(id.to_owned(), value).is_some()
        {
            return Err(INVALID);
        }
        Ok(())
    }

    fn remove(&mut self, key: i64) {
        if let Some(id) = self.keys.remove(&key) {
            self.values.remove(&id);
        }
    }
}

struct Project {
    version: i64,
    checkout: String,
    actor: String,
}

struct WorkspaceTask {
    project: String,
    version: i64,
    execution: Option<String>,
}

struct Execution {
    id: String,
    owner_epoch: i64,
    task: String,
    runtime_task: String,
    version: i64,
}

#[derive(Default)]
struct Watermark {
    key: i64,
    high: i64,
    floor: i64,
}

struct Entry {
    entity: String,
    kind: String,
    key: i64,
}

#[derive(Default)]
struct Rows {
    unfinished: HashSet<i64>,
    projects: Keyed<Project>,
    tasks: Keyed<WorkspaceTask>,
    executions: Keyed<Execution>,
    watermarks: Keyed<Watermark>,
    entries: HashMap<String, BTreeMap<i64, Entry>>,
    entry_keys: BTreeMap<i64, (String, i64)>,
}

impl Rows {
    fn window(
        &self,
        project: &str,
        actor: &str,
        checkout: &str,
        after: i64,
    ) -> CoreResult<NotificationWindow> {
        let binding = self
            .projects
            .values
            .get(project)
            .ok_or(CoreError::Refused("project_inactive"))?;
        if binding.checkout != checkout || binding.actor != actor {
            return refuse("unauthorized");
        }
        let (high, floor) = self
            .watermarks
            .values
            .get(project)
            .map_or((0, 0), |state| (state.high, state.floor));
        if after < floor || after > high {
            return refuse("resync_required");
        }
        if after == high {
            return Ok((high, Vec::new()));
        }
        let mut cursor = after;
        let mut entries = Vec::new();
        if let Some(rows) = self.entries.get(project) {
            for (&seq, entry) in
                rows.range((std::ops::Bound::Excluded(after), std::ops::Bound::Unbounded))
            {
                if entries.len() == outbox::RETENTION as usize || cursor.checked_add(1) != Some(seq)
                {
                    return refuse("resync_required");
                }
                entries.push((seq, entry.entity.clone(), entry.kind.clone()));
                cursor = seq;
            }
        }
        if cursor != high {
            return refuse("resync_required");
        }
        Ok((high, entries))
    }

    fn observe(&mut self, change: Change<'_>) -> CoreResult<()> {
        match change {
            Change::Reset => *self = Self::default(),
            Change::Row {
                table,
                columns,
                row,
            } => self.insert(table, Fields(columns, row))?,
            Change::Delta {
                table,
                columns,
                touched,
                rows,
            } => {
                self.remove(table, touched)?;
                for row in rows {
                    self.insert(table, Fields(columns, row))?;
                }
            }
            Change::Activity(activity) => self.activity(activity)?,
            Change::Sequences(_) => {}
        }
        Ok(())
    }

    fn insert(&mut self, table: &str, row: Fields<'_>) -> CoreResult<()> {
        match table {
            "runtime_tasks" => {
                if !matches!(row.text("state")?, "COMPLETED" | "CANCELLED" | "FAILED") {
                    self.unfinished.insert(row.integer("rowid")?);
                }
                Ok(())
            }
            "workspace_projects" => self.projects.insert(
                row.integer("rowid")?,
                row.text("project_id")?,
                Project {
                    version: row.integer("version")?,
                    checkout: row.text("project_root")?.to_owned(),
                    actor: row.text("activated_by")?.to_owned(),
                },
            ),
            "workspace_tasks" => self.tasks.insert(
                row.integer("sequence")?,
                row.text("task_id")?,
                WorkspaceTask {
                    project: row.text("project_id")?.to_owned(),
                    version: row.integer("version")?,
                    execution: match row.get("execution_id")? {
                        Cell::Null => None,
                        Cell::Text(value) => Some(value.clone()),
                        _ => return Err(INVALID),
                    },
                },
            ),
            "workspace_executions" => self.executions.insert(
                row.integer("rowid")?,
                row.text("acp_session_id")?,
                Execution {
                    id: row.text("execution_id")?.to_owned(),
                    owner_epoch: row.integer("owner_epoch")?,
                    task: row.text("task_id")?.to_owned(),
                    runtime_task: row.text("runtime_task_id")?.to_owned(),
                    version: row.integer("version")?,
                },
            ),
            "workspace_outbox_state" => {
                let key = row.integer("rowid")?;
                let high = row.integer("high_watermark")?;
                let floor = row.integer("retained_floor")?;
                if !(0..=high).contains(&floor) {
                    return Err(INVALID);
                }
                self.watermarks
                    .insert(key, row.text("project_id")?, Watermark { key, high, floor })
            }
            "workspace_outbox" => self.insert_entry(
                row.integer("rowid")?,
                row.text("project_id")?,
                row.integer("sequence")?,
                row.text("entity_id")?,
                row.text("kind")?,
            ),
            _ => Ok(()),
        }
    }

    fn remove(&mut self, table: &str, touched: &[Record]) -> CoreResult<()> {
        if !matches!(
            table,
            "runtime_tasks"
                | "workspace_projects"
                | "workspace_tasks"
                | "workspace_executions"
                | "workspace_outbox_state"
                | "workspace_outbox"
        ) {
            return Ok(());
        }
        for key in touched {
            let [Cell::Integer(key)] = key.as_slice() else {
                return Err(INVALID);
            };
            match table {
                "runtime_tasks" => {
                    self.unfinished.remove(key);
                }
                "workspace_projects" => self.projects.remove(*key),
                "workspace_tasks" => self.tasks.remove(*key),
                "workspace_executions" => self.executions.remove(*key),
                "workspace_outbox_state" => self.watermarks.remove(*key),
                "workspace_outbox" => {
                    if let Some((project, seq)) = self.entry_keys.remove(key) {
                        let rows = self.entries.get_mut(&project).ok_or(INVALID)?;
                        rows.remove(&seq);
                        if rows.is_empty() {
                            self.entries.remove(&project);
                        }
                    }
                }
                _ => unreachable!(),
            }
        }
        Ok(())
    }

    fn insert_entry(
        &mut self,
        key: i64,
        project: &str,
        seq: i64,
        entity: &str,
        kind: &str,
    ) -> CoreResult<()> {
        if seq <= 0
            || self
                .entry_keys
                .insert(key, (project.to_owned(), seq))
                .is_some()
            || self
                .entries
                .entry(project.to_owned())
                .or_default()
                .insert(
                    seq,
                    Entry {
                        entity: entity.to_owned(),
                        kind: kind.to_owned(),
                        key,
                    },
                )
                .is_some()
        {
            return Err(INVALID);
        }
        Ok(())
    }

    fn activity(&mut self, activity: &Activity) -> CoreResult<()> {
        let mut seen = HashSet::new();
        let mut tasks = HashSet::new();
        // SQL replay invalidates each bound session at its first appearance.
        let sessions = activity
            .rows
            .iter()
            .map(|row| row.session.as_str())
            .chain(activity.transcript.iter().map(|row| row.session.as_str()));
        for session in sessions.filter(|session| seen.insert(*session)) {
            let Some(execution) = self.executions.values.get_mut(session) else {
                continue;
            };
            let task = self.tasks.values.get_mut(&execution.task).ok_or(INVALID)?;
            if execution.runtime_task != activity.task_activity
                || !tasks.insert(execution.task.clone())
                || !outbox::valid_id(&execution.id)
                || !outbox::valid_id(&execution.task)
                || !outbox::valid_id(&task.project)
            {
                return Err(INVALID);
            }
            execution.version = next_version(execution.version)?;
            task.version = next_version(task.version)?;
            let binding = self.projects.values.get_mut(&task.project).ok_or(INVALID)?;
            binding.version = next_version(binding.version)?;
            let project = task.project.clone();
            let execution_id = execution.id.clone();
            let task_id = execution.task.clone();
            self.append(&project, &task_id, "task")?;
            self.append(&project, &execution_id, "execution_history")?;
        }
        Ok(())
    }

    fn append(&mut self, project: &str, entity: &str, kind: &str) -> CoreResult<()> {
        if !self.watermarks.values.contains_key(project) {
            let key = next_rowid(&self.watermarks.keys)?;
            self.watermarks.insert(
                key,
                project,
                Watermark {
                    key,
                    ..Watermark::default()
                },
            )?;
        }
        let watermark = self.watermarks.values.get_mut(project).ok_or(INVALID)?;
        let seq = next_version(watermark.high)?;
        let floor = outbox::retention_floor(seq);
        watermark.high = seq;
        watermark.floor = floor;
        let key = next_rowid(&self.entry_keys)?;
        self.insert_entry(key, project, seq, entity, kind)?;
        let rows = self.entries.get_mut(project).ok_or(INVALID)?;
        while rows.first_key_value().is_some_and(|(&seq, _)| seq <= floor) {
            if let Some((_, entry)) = rows.pop_first() {
                self.entry_keys.remove(&entry.key);
            }
        }
        Ok(())
    }
}

fn next_version(previous: i64) -> CoreResult<i64> {
    previous
        .checked_add(1)
        .filter(|next| *next > 0)
        .ok_or(INVALID)
}

fn next_rowid<T>(rows: &BTreeMap<i64, T>) -> CoreResult<i64> {
    rows.last_key_value()
        .map_or(0, |(&key, _)| key)
        .checked_add(1)
        .ok_or(INVALID)
}

#[cfg(test)]
mod tests {
    use super::super::Batch;
    use super::*;
    use crate::store::{
        file_state::{activity::Update, memory, replay, rows::Catalog, scratch, scratch_db},
        journal::tests::Scratch,
    };
    use rusqlite::Connection;

    fn projected(db: &Connection, after: i64) -> CoreResult<NotificationWindow> {
        let high = db.query_row(
            "SELECT high_watermark FROM workspace_outbox_state WHERE project_id='p'",
            [],
            |row| row.get(0),
        )?;
        let rows = db
            .prepare(
                "SELECT sequence,entity_id,kind FROM workspace_outbox
                 WHERE project_id='p' AND sequence>? ORDER BY sequence",
            )?
            .query_map([after], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok((high, rows))
    }

    #[test]
    fn incremental_notifications_match_replay_after_activity_pruning_and_deletion() -> CoreResult<()>
    {
        let state = Scratch::new();
        let root = &state.0;
        let id = uuid::Uuid::new_v4().simple().to_string();
        let source = memory()?;
        source.execute_batch(
            "INSERT INTO tasks VALUES ('runtime','/fixture','now');
             INSERT INTO acp_host_sessions VALUES ('s','/fixture','runtime','{}','{}','[]','now',NULL);
             INSERT INTO workspace_projects VALUES ('p','/fixture','owner','now',1);
             INSERT INTO workspace_tasks(task_id,project_id,description,created_at)
               VALUES ('task','p','description','now');
             INSERT INTO workspace_executions VALUES ('execution','task','runtime','s',1,1,'now');
             INSERT INTO workspace_outbox_state VALUES ('p',10000,0);
             INSERT INTO workspace_outbox VALUES
               ('p',1,'old','task','task',1,'now','old'),
               ('p',3,'old3','task','task',1,'now','old'),
               ('p',4,'old4','task','task',1,'now','old');",
        )?;
        let mut writer = log::create(root, &id, &Catalog::load(&source)?.snapshot(&source)?)?;
        let mut reader = NotificationReader::default();
        reader.refresh(root, &id, "/fixture")?;
        assert_eq!(
            reader.rows.window("p", "owner", "/fixture", 10000)?,
            (10000, vec![])
        );
        assert_eq!(
            reader
                .rows
                .window("p", "other", "/fixture", 10000)
                .unwrap_err()
                .code(),
            "unauthorized"
        );

        let activity = Activity {
            task_activity: "runtime".into(),
            seed: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            at: "later".into(),
            rows: vec![
                Update {
                    session: "s".into(),
                    seq: 0,
                    body: "{}".into(),
                    created: "later".into(),
                },
                Update {
                    session: "s".into(),
                    seq: 1,
                    body: "{}".into(),
                    created: "later".into(),
                },
            ],
            transcript: Vec::new(),
        };
        log::append_routed(
            root,
            &id,
            &mut writer,
            Some("runtime"),
            &serde_json::to_vec(&activity)?,
        )?;
        let projection = scratch::Scratch::new(root)?;
        let db = scratch_db(&projection, true)?;
        let catalog = Catalog::load(&db)?;
        catalog.install(&db)?;
        let mut cursor = log::Cursor::default();
        replay(&db, root, &id, &mut cursor, &catalog)?;
        reader.refresh(root, &id, "/fixture")?;
        let window = reader.rows.window("p", "owner", "/fixture", 10000)?;
        assert_eq!(window, projected(&db, 10000)?);
        assert_eq!(window.1.len(), 2);
        assert_eq!(reader.rows.watermarks.values["p"].floor, 2);
        assert_eq!(
            reader
                .rows
                .window("p", "owner", "/fixture", 1)
                .unwrap_err()
                .code(),
            "resync_required"
        );

        let events = [("draft", "task", 1), ("p", "unknown", 2)];
        let metadata =
            |db: &Connection| -> CoreResult<Vec<(i64, i64, String, String, i64, String)>> {
                Ok(db
                    .prepare(
                        "SELECT rowid,sequence,entity_id,kind,entity_version,payload_digest
                 FROM workspace_outbox ORDER BY sequence",
                    )?
                    .query_map([], |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                        ))
                    })?
                    .collect::<Result<Vec<_>, _>>()?)
            };
        let tx = db.unchecked_transaction()?;
        for (entity, kind, version) in events {
            outbox::append_tx(&tx, "p", entity, kind, version)?;
        }
        let expected = metadata(&tx)?;
        tx.rollback()?;
        let delta = serde_json::to_vec(&Batch {
            snapshot: false,
            tables: reader.draft_outbox("p", &events)?,
            sequences: catalog.sequences(&db)?,
        })?;
        log::append(root, &id, &mut writer, &delta)?;
        reader.refresh(root, &id, "/fixture")?;
        replay(&db, root, &id, &mut cursor, &catalog)?;
        assert_eq!(metadata(&db)?, expected);
        assert_eq!(reader.rows.watermarks.values["p"].floor, 4);
        assert_eq!(
            reader.rows.window("p", "owner", "/fixture", 10002)?,
            projected(&db, 10002)?
        );

        let tx = db.unchecked_transaction()?;
        tx.execute("DELETE FROM workspace_outbox WHERE sequence=10001", [])?;
        let delta = catalog.take(&tx)?;
        tx.rollback()?;
        log::append(root, &id, &mut writer, &delta)?;
        reader.refresh(root, &id, "/fixture")?;
        replay(&db, root, &id, &mut cursor, &catalog)?;
        assert_eq!(
            reader
                .rows
                .window("p", "owner", "/fixture", 10000)
                .unwrap_err()
                .code(),
            "resync_required"
        );
        assert_eq!(
            reader.rows.window("p", "owner", "/fixture", 10001)?,
            projected(&db, 10001)?
        );
        Ok(())
    }
}
