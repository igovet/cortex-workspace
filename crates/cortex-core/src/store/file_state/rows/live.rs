//! Incremental publication preflight over committed file state. Keep a tail
//! per session and reconstruct it from files when an ordinary delta removes
//! a winning row.

use super::{binding::Binding, scan::scan_changes, Cell, Change, Record};
use crate::{
    store::file_state::{activity::Activity, log},
    CoreError, CoreResult,
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::Path,
    sync::Arc,
};

const STORAGE: CoreError = CoreError::Refused("unsupported_storage");
const ACTIVITY: CoreError = CoreError::Refused("invalid_task_history");
pub(super) const REBUILD_TAILS: &str = "history_stream_tail_rebuild_required";

#[derive(Default)]
pub(in crate::store::file_state) struct LiveReader {
    generation: String,
    project_root: String,
    binding: Binding,
    cursor: log::Cursor,
    state: LiveState,
}

impl LiveReader {
    pub(in crate::store::file_state) fn refresh(
        &mut self,
        root: &Path,
        generation: &str,
        project_root: &str,
    ) -> CoreResult<&log::Cursor> {
        if self.generation != generation || self.project_root != project_root {
            *self = Self::default();
            self.generation = generation.to_owned();
            self.project_root = project_root.to_owned();
        }
        let mut scanned = self.scan(root, generation, project_root);
        if matches!(scanned, Err(CoreError::Refused(REBUILD_TAILS))) {
            // The compact cursor cannot identify the predecessor of a
            // deleted tail. Rebuild once and retain only the new maxima.
            self.binding = Binding::default();
            self.cursor = log::Cursor::default();
            self.state = LiveState::rebuilding();
            scanned = self.scan(root, generation, project_root);
            if scanned.is_ok() {
                self.state.compact();
            }
        }
        if let Err(error) = scanned {
            *self = Self::default();
            return Err(error);
        }
        Ok(&self.cursor)
    }

    fn scan(&mut self, root: &Path, generation: &str, project_root: &str) -> CoreResult<()> {
        let scanned = scan_changes(
            root,
            generation,
            &self.cursor,
            &mut self.binding,
            |change| self.state.observe(change),
        )?;
        match scanned {
            Some(next) => {
                self.binding.validate(project_root)?;
                self.cursor.advance(next);
            }
            None if self.cursor.position().0 != 0 => {}
            None => return Err(CoreError::Refused("file_state_log_corrupt")),
        }
        Ok(())
    }

    pub(in crate::store::file_state) fn validate(
        &self,
        task: &str,
        session: &str,
        seq: i64,
    ) -> CoreResult<()> {
        if self.state.last(session).checked_add(1) != Some(seq) {
            return Err(CoreError::Refused("history_stream_sequence_conflict"));
        }
        self.state.validate_binding(task, session)
    }

    pub(in crate::store::file_state) fn preflight(&self, activity: &Activity) -> CoreResult<()> {
        self.state.preflight(activity)
    }
}

struct WorkspaceTask {
    project: String,
    version: i64,
}

struct Execution {
    id: String,
    task: String,
    runtime_task: String,
    version: i64,
}

// Deltas identify deleted rows by a physical key and inserted rows by both a
// physical and a logical key. Keep both mappings for exact replacements.
struct Keyed<T> {
    ids: HashMap<i64, String>,
    rows: HashMap<String, T>,
}

impl<T> Default for Keyed<T> {
    fn default() -> Self {
        Self {
            ids: HashMap::new(),
            rows: HashMap::new(),
        }
    }
}

impl<T> Keyed<T> {
    fn insert(&mut self, key: i64, id: &str, row: T) -> CoreResult<()> {
        if self.ids.insert(key, id.to_owned()).is_some()
            || self.rows.insert(id.to_owned(), row).is_some()
        {
            return Err(STORAGE);
        }
        Ok(())
    }

    fn remove(&mut self, key: i64) {
        if let Some(id) = self.ids.remove(&key) {
            self.rows.remove(&id);
        }
    }
}

enum History {
    Compact(HistoryTails),
    Rebuild(HistoryRows),
}

impl Default for History {
    fn default() -> Self {
        Self::Compact(HistoryTails::default())
    }
}

impl History {
    fn insert(&mut self, key: i64, session: &str, seq: i64) -> CoreResult<()> {
        match self {
            Self::Compact(tails) => {
                tails.insert(key, session, seq);
                Ok(())
            }
            Self::Rebuild(rows) => rows.insert(key, session, seq),
        }
    }

    fn remove(&mut self, key: i64) -> CoreResult<()> {
        match self {
            Self::Compact(tails) => {
                if tails.max_key == Some(key) || tails.tail_keys.contains(&key) {
                    return Err(CoreError::Refused(REBUILD_TAILS));
                }
            }
            Self::Rebuild(rows) => rows.remove(key),
        }
        Ok(())
    }

    fn last(&self, session: &str) -> i64 {
        match self {
            Self::Compact(tails) => tails.sessions.get(session).map_or(-1, |&(seq, _)| seq),
            Self::Rebuild(rows) => rows.last(session),
        }
    }

    fn max_key(&self) -> i64 {
        match self {
            Self::Compact(tails) => tails.max_key.unwrap_or(0),
            Self::Rebuild(rows) => rows.max_key(),
        }
    }

    fn compact(&mut self) {
        if let Self::Rebuild(rows) = self {
            let mut tails = HistoryTails::default();
            for (&key, (session, seq)) in &rows.rows {
                tails.insert(key, session, *seq);
            }
            *self = Self::Compact(tails);
        }
    }
}

#[derive(Default)]
struct HistoryTails {
    sessions: HashMap<String, (i64, i64)>,
    tail_keys: HashSet<i64>,
    max_key: Option<i64>,
}

impl HistoryTails {
    fn insert(&mut self, key: i64, session: &str, seq: i64) {
        self.max_key = Some(self.max_key.map_or(key, |previous| previous.max(key)));
        match self.sessions.get_mut(session) {
            Some((latest, latest_key)) if seq > *latest => {
                self.tail_keys.remove(latest_key);
                *latest = seq;
                *latest_key = key;
            }
            Some(_) => return,
            None => {
                self.sessions.insert(session.to_owned(), (seq, key));
            }
        }
        self.tail_keys.insert(key);
    }
}

#[derive(Default)]
struct HistoryRows {
    rows: BTreeMap<i64, (Arc<str>, i64)>,
    sessions: HashMap<Arc<str>, BTreeSet<i64>>,
}

impl HistoryRows {
    fn insert(&mut self, key: i64, id: &str, seq: i64) -> CoreResult<()> {
        let session = self
            .sessions
            .get_key_value(id)
            .map_or_else(|| Arc::from(id), |(stored, _)| Arc::clone(stored));
        if self.rows.insert(key, (Arc::clone(&session), seq)).is_some()
            || !self.sessions.entry(session).or_default().insert(seq)
        {
            return Err(STORAGE);
        }
        Ok(())
    }

    fn remove(&mut self, key: i64) {
        if let Some((id, seq)) = self.rows.remove(&key) {
            if let Some(sequences) = self.sessions.get_mut(&id) {
                sequences.remove(&seq);
                if sequences.is_empty() {
                    self.sessions.remove(&id);
                }
            }
        }
    }

    fn last(&self, session: &str) -> i64 {
        self.sessions
            .get(session)
            .and_then(BTreeSet::last)
            .copied()
            .unwrap_or(-1)
    }

    fn max_key(&self) -> i64 {
        self.rows.last_key_value().map_or(0, |(&key, _)| key)
    }
}

#[derive(Default)]
pub(super) struct LiveState {
    sessions: Keyed<Option<String>>,
    executions: Keyed<Execution>,
    tasks: Keyed<WorkspaceTask>,
    updates: History,
    transcript: History,
    transcript_counter: i64,
}

impl LiveState {
    pub(super) fn sessions(&self) -> impl Iterator<Item = (&str, Option<&str>)> {
        self.sessions
            .rows
            .iter()
            .map(|(id, task)| (id.as_str(), task.as_deref()))
    }

    pub(super) fn transcript_key(&self) -> i64 {
        self.transcript.max_key().max(self.transcript_counter)
    }

    pub(super) fn update_key(&self) -> i64 {
        self.updates.max_key()
    }

    pub(super) fn compact(&mut self) {
        self.updates.compact();
        self.transcript.compact();
    }

    pub(super) fn rebuilding() -> Self {
        Self {
            updates: History::Rebuild(HistoryRows::default()),
            transcript: History::Rebuild(HistoryRows::default()),
            ..Self::default()
        }
    }

    pub(super) fn last(&self, session: &str) -> i64 {
        self.updates
            .last(session)
            .max(self.transcript.last(session))
    }

    fn validate_binding(&self, task: &str, session: &str) -> CoreResult<()> {
        if session.is_empty()
            || self.sessions.rows.get(session).and_then(Option::as_deref) != Some(task)
        {
            return Err(ACTIVITY);
        }
        if let Some(execution) = self.executions.rows.get(session) {
            let workspace_task = self.tasks.rows.get(&execution.task).ok_or(ACTIVITY)?;
            if execution.runtime_task != task
                || !valid_id(&execution.id)
                || !valid_id(&execution.task)
                || !valid_id(&workspace_task.project)
                || execution.version == i64::MAX
                || workspace_task.version == i64::MAX
            {
                return Err(ACTIVITY);
            }
        }
        Ok(())
    }

    pub(super) fn preflight(&self, activity: &Activity) -> CoreResult<()> {
        let count = activity.rows.len().max(activity.transcript.len());
        if activity.rows.is_empty() == activity.transcript.is_empty()
            || count > 64
            || activity.task_activity.is_empty()
            || activity.at.is_empty()
            || activity.seed.len() != 32
            || !activity.seed.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(ACTIVITY);
        }
        let max_key = if activity.rows.is_empty() {
            self.transcript_key()
        } else {
            self.updates.max_key().max(0)
        };
        max_key.checked_add(count as i64).ok_or(ACTIVITY)?;
        let mut last = HashMap::new();
        let mut workspace_tasks = HashSet::new();
        let mut next = |session, seq, created: &str| {
            if self
                .check_next(
                    &activity.task_activity,
                    &mut last,
                    &mut workspace_tasks,
                    session,
                    seq,
                )
                .is_err()
                || created.is_empty()
            {
                return Err(ACTIVITY);
            }
            Ok(())
        };
        for row in &activity.rows {
            next(row.session.as_str(), row.seq, &row.created)?;
            serde_json::from_str::<serde::de::IgnoredAny>(&row.body).map_err(|_| ACTIVITY)?;
        }
        for row in &activity.transcript {
            next(row.session.as_str(), row.seq, &row.created)?;
            if row.kind != "agent_message"
                || row.attachments.is_some()
                || row.message_id.is_none()
                || row.text.is_empty()
            {
                return Err(ACTIVITY);
            }
        }
        Ok(())
    }

    fn check_next<'a>(
        &'a self,
        task: &str,
        last: &mut HashMap<&'a str, i64>,
        workspace_tasks: &mut HashSet<&'a str>,
        session: &'a str,
        seq: i64,
    ) -> CoreResult<()> {
        let previous = match last.insert(session, seq) {
            Some(previous) => previous,
            None => {
                self.validate_binding(task, session)?;
                if self
                    .executions
                    .rows
                    .get(session)
                    .is_some_and(|execution| !workspace_tasks.insert(&execution.task))
                {
                    return Err(ACTIVITY);
                }
                self.last(session)
            }
        };
        if seq < 0 || previous.checked_add(1) != Some(seq) {
            return Err(ACTIVITY);
        }
        Ok(())
    }

    fn apply_activity(&mut self, activity: &Activity) -> CoreResult<()> {
        self.preflight(activity)?;
        let mut sessions = HashSet::new();
        for row in &activity.rows {
            let key = self.updates.max_key().max(0) + 1;
            self.updates.insert(key, &row.session, row.seq)?;
            sessions.insert(row.session.as_str());
        }
        for row in &activity.transcript {
            let key = self.transcript_key() + 1;
            self.transcript.insert(key, &row.session, row.seq)?;
            self.transcript_counter = key;
            sessions.insert(row.session.as_str());
        }
        for session in sessions {
            if let Some(execution) = self.executions.rows.get_mut(session) {
                execution.version += 1;
                self.tasks
                    .rows
                    .get_mut(&execution.task)
                    .ok_or(ACTIVITY)?
                    .version += 1;
            }
        }
        Ok(())
    }

    pub(super) fn observe(&mut self, change: Change<'_>) -> CoreResult<()> {
        match change {
            Change::Reset => {
                *self = if matches!(self.updates, History::Rebuild(_)) {
                    Self::rebuilding()
                } else {
                    Self::default()
                };
            }
            Change::Row {
                table,
                columns,
                row,
            } => self.insert(table, columns, row)?,
            Change::Delta {
                table,
                columns,
                touched,
                rows,
            } => {
                for key in touched {
                    self.remove(table, key)?;
                }
                for row in rows {
                    self.insert(table, columns, row)?;
                }
            }
            Change::Sequences(Some(sequences)) => {
                self.transcript_counter = sequences
                    .iter()
                    .find(|(_, name, _)| name == "host_transcript")
                    .map_or(0, |(_, _, seq)| *seq);
            }
            Change::Sequences(None) => {}
            Change::Activity(activity) => self.apply_activity(activity)?,
        }
        Ok(())
    }

    fn insert(&mut self, table: &str, columns: &[String], row: &[Cell]) -> CoreResult<()> {
        let field = |name| {
            super::column(columns, name)
                .and_then(|i| row.get(i))
                .ok_or(STORAGE)
        };
        let text = |name| match field(name)? {
            Cell::Text(text) => Ok(text.as_str()),
            _ => Err(STORAGE),
        };
        let number = |name| match field(name)? {
            Cell::Integer(value) => Ok(*value),
            _ => Err(STORAGE),
        };
        match table {
            "acp_host_sessions" => {
                let task = match field("task_id")? {
                    Cell::Null => None,
                    Cell::Text(task) => Some(task.clone()),
                    _ => return Err(STORAGE),
                };
                self.sessions
                    .insert(number("rowid")?, text("session_id")?, task)
            }
            "workspace_executions" => self.executions.insert(
                number("rowid")?,
                text("acp_session_id")?,
                Execution {
                    id: text("execution_id")?.to_owned(),
                    task: text("task_id")?.to_owned(),
                    runtime_task: text("runtime_task_id")?.to_owned(),
                    version: number("version")?,
                },
            ),
            "workspace_tasks" => self.tasks.insert(
                number("sequence")?,
                text("task_id")?,
                WorkspaceTask {
                    project: text("project_id")?.to_owned(),
                    version: number("version")?,
                },
            ),
            "host_updates" => {
                self.updates
                    .insert(number("rowid")?, text("session_id")?, number("seq")?)
            }
            "host_transcript" => {
                self.transcript
                    .insert(number("id")?, text("session_id")?, number("seq")?)
            }
            _ => Ok(()),
        }
    }

    fn remove(&mut self, table: &str, key: &Record) -> CoreResult<()> {
        if !matches!(
            table,
            "acp_host_sessions"
                | "workspace_executions"
                | "workspace_tasks"
                | "host_updates"
                | "host_transcript"
        ) {
            return Ok(());
        }
        let [Cell::Integer(key)] = key.as_slice() else {
            return Err(STORAGE);
        };
        match table {
            "acp_host_sessions" => self.sessions.remove(*key),
            "workspace_executions" => self.executions.remove(*key),
            "workspace_tasks" => self.tasks.remove(*key),
            "host_updates" => self.updates.remove(*key)?,
            "host_transcript" => self.transcript.remove(*key)?,
            _ => unreachable!(),
        }
        Ok(())
    }
}

fn valid_id(id: &str) -> bool {
    // SQLite length(TEXT) stops at the first NUL.
    (1..=128).contains(&id.chars().take_while(|&ch| ch != '\0').count())
}
