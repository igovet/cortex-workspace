//! Native display bindings and positions from one committed file prefix.
use super::{
    assignments::AssignmentRows,
    binding::Binding,
    column,
    live::{LiveState, REBUILD_TAILS},
    scan_changes, Cell, Change,
};
use crate::store::file_state::{activity::Activity, log};
use crate::{CoreError, CoreResult};
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};

mod prior;
const CACHE_SIZE: usize = 4;
const INVALID: CoreError = CoreError::Refused("unsupported_storage");
const UNSUPPORTED_CLIENT: CoreError = CoreError::Refused("unsupported_display_client");
type Positions = Vec<(String, i64, bool)>;
type Snapshot = (String, String, String, Option<String>, Positions);

#[derive(Default)]
struct TaskDisplay {
    cursor: log::Cursor,
    binding: Binding,
    assignments: AssignmentRows,
    live: LiveState,
    sessions: BTreeMap<i64, (String, Cell)>,
    recent: prior::Recent,
    messages: super::display_message::DisplayMessages,
}

impl TaskDisplay {
    fn refresh(&mut self, root: &Path, id: &str, project_root: &str, task: &str) -> CoreResult<()> {
        match self.scan(root, id, project_root, task) {
            Err(CoreError::Refused(REBUILD_TAILS)) => {
                *self = Self {
                    live: LiveState::rebuilding(),
                    messages: super::display_message::DisplayMessages::rebuilding(),
                    ..Self::default()
                };
                self.scan(root, id, project_root, task)?;
                self.live.compact();
                self.messages.compact();
                Ok(())
            }
            result => result,
        }
    }

    fn scan(&mut self, root: &Path, id: &str, project_root: &str, task: &str) -> CoreResult<()> {
        let next = scan_changes(root, id, &self.cursor, &mut self.binding, |change| {
            self.assignments.observe(task, &change)?;
            match &change {
                Change::Reset => {
                    self.sessions.clear();
                    self.recent = prior::Recent::default();
                }
                Change::Row {
                    table: "acp_host_sessions",
                    columns,
                    row,
                } => {
                    insert_session(&mut self.sessions, task, columns, row)?;
                }
                Change::Delta {
                    table: "acp_host_sessions",
                    columns,
                    touched,
                    rows,
                } => {
                    for key in *touched {
                        let [Cell::Integer(key)] = key.as_slice() else {
                            return Err(INVALID);
                        };
                        self.sessions.remove(key);
                    }
                    for row in *rows {
                        insert_session(&mut self.sessions, task, columns, row)?;
                    }
                }
                Change::Row {
                    table: "host_updates",
                    columns,
                    row,
                } => {
                    let (_, session, seq, raw) = prior::update(columns, row)?;
                    self.recent.insert(
                        session,
                        seq,
                        raw,
                        self.sessions.values().any(|(id, _)| id == session),
                    );
                }
                Change::Delta {
                    table: "host_updates",
                    columns,
                    touched,
                    rows,
                } => {
                    if touched.iter().any(|key| !matches!(key.as_slice(), [Cell::Integer(key)] if *key > self.live.update_key())) {
                        self.recent.invalidate();
                    }
                    for row in *rows {
                        let (_, session, seq, raw) = prior::update(columns, row)?;
                        self.recent.insert(
                            session,
                            seq,
                            raw,
                            self.sessions.values().any(|(id, _)| id == session),
                        );
                    }
                }
                Change::Activity(activity) => {
                    for row in &activity.rows {
                        self.recent.insert(
                            &row.session,
                            row.seq,
                            &row.body,
                            self.sessions.values().any(|(id, _)| id == &row.session),
                        );
                    }
                }
                _ => {}
            }
            self.messages.observe(task, &change, self.live.transcript_key())?;
            self.live.observe(change)
        })?;
        match next {
            Some(next) => {
                self.binding.validate(project_root)?;
                self.cursor.advance(next);
            }
            None if self.cursor.position().0 == 0 => {
                return Err(CoreError::Refused("file_state_log_corrupt"));
            }
            None => {}
        }
        Ok(())
    }

    fn positions(&self) -> CoreResult<Positions> {
        let mut positions = Vec::new();
        for (session, info) in self.sessions.values() {
            if let Some(workspace) = display_client(info)? {
                let seq = self.live.last(session).checked_add(1).ok_or(INVALID)?;
                positions.push((session.clone(), seq, workspace));
            }
        }
        if positions.len() > 2 {
            return Err(CoreError::Refused("native_activity_binding_ambiguous"));
        }
        Ok(positions)
    }
}

fn insert_session(
    sessions: &mut BTreeMap<i64, (String, Cell)>,
    task: &str,
    columns: &[String],
    row: &[Cell],
) -> CoreResult<()> {
    let field = |name| {
        column(columns, name)
            .and_then(|i| row.get(i))
            .ok_or(INVALID)
    };
    if !matches!(field("task_id")?, Cell::Text(value) if value == task) {
        return Ok(());
    }
    let (Cell::Integer(key), Cell::Text(session), info) =
        (field("rowid")?, field("session_id")?, field("client_info")?)
    else {
        return Err(INVALID);
    };
    if sessions
        .insert(*key, (session.clone(), info.clone()))
        .is_some()
    {
        return Err(INVALID);
    }
    Ok(())
}

fn display_client(info: &Cell) -> CoreResult<Option<bool>> {
    let Cell::Text(text) = info else {
        return Err(UNSUPPORTED_CLIENT);
    };
    match text.as_str() {
        r#"{"name":"cortex-native"}"# => return Ok(Some(true)),
        r#"{"name":"cortex-rust-acp"}"# => return Ok(Some(false)),
        "{}" => return Ok(None),
        _ => {}
    }
    // Keep unsupported JSON spellings on the ordered path rather than
    // selecting a different display session from the SQL reader.
    if text.contains('\\') {
        return Err(UNSUPPORTED_CLIENT);
    }
    let json: serde_json::Value = serde_json::from_str(text).map_err(|_| UNSUPPORTED_CLIENT)?;
    if !json.is_object() {
        return Ok(None);
    }
    #[derive(serde::Deserialize)]
    struct Client {
        #[serde(default)]
        name: serde_json::Value,
    }
    let client: Client = serde_json::from_str(text).map_err(|_| UNSUPPORTED_CLIENT)?;
    Ok((client.name == "cortex-rust-acp").then_some(false))
}

#[derive(Default)]
pub(in crate::store) struct DisplayReader {
    key: Option<(PathBuf, String, String)>,
    tasks: VecDeque<(String, TaskDisplay)>,
    empty: log::Cursor,
}

impl DisplayReader {
    pub(in crate::store) fn refresh(
        &mut self,
        root: &Path,
        generation: &str,
        project_root: &str,
        task: &str,
    ) -> CoreResult<()> {
        if !self.key.as_ref().is_some_and(|(path, id, checkout)| {
            path == root && id == generation && checkout == project_root
        }) {
            *self = Self::default();
            self.key = Some((
                root.to_owned(),
                generation.to_owned(),
                project_root.to_owned(),
            ));
        }
        let cached = self.tasks.iter().position(|(id, _)| id == task);
        let mut entry = cached
            .and_then(|index| self.tasks.remove(index))
            .unwrap_or_else(|| (task.to_owned(), TaskDisplay::default()));
        entry.1.refresh(root, generation, project_root, task)?;
        if self.tasks.len() == CACHE_SIZE {
            self.tasks.pop_back();
        }
        self.tasks.push_front(entry);
        Ok(())
    }

    pub(in crate::store) fn snapshot(
        &self,
        task: &str,
        channel: &str,
        engine_session: &str,
    ) -> CoreResult<Snapshot> {
        let Some((_, display)) = self.tasks.front().filter(|(id, _)| id == task) else {
            return Err(INVALID);
        };
        let (task, attempt, role, stage) =
            display
                .assignments
                .display_binding(task, channel, engine_session)?;
        Ok((task, attempt, role, stage, display.positions()?))
    }

    pub(in crate::store) fn prior(
        &self,
        task: &str,
        attempt: &str,
        call: &str,
    ) -> CoreResult<Option<(String, i64, String, bool)>> {
        let Some((_, display)) = self.tasks.front().filter(|(id, _)| id == task) else {
            return Err(INVALID);
        };
        let (root, generation, checkout) = self.key.as_ref().ok_or(INVALID)?;
        let id = format!("{attempt}:{call}");
        for (session, _) in display.sessions.values().take(3) {
            let result = match display.recent.get(session, &id) {
                Some(result) => result,
                None => prior::exact(
                    root,
                    generation,
                    checkout,
                    &display.cursor,
                    session,
                    &id,
                    display.live.last(session),
                )?,
            };
            if result.is_some() {
                return Ok(result);
            }
        }
        Ok(None)
    }

    pub(in crate::store) fn previous_message(
        &self,
        task: &str,
        channel: &str,
        session: &str,
        seq: i64,
    ) -> CoreResult<Option<String>> {
        let Some((_, display)) = self.tasks.front().filter(|(id, _)| id == task) else {
            return Err(INVALID);
        };
        display.messages.previous(channel, session, seq)
    }

    pub(in crate::store::file_state) fn cursor(&self) -> &log::Cursor {
        self.tasks
            .front()
            .map_or(&self.empty, |(_, task)| &task.cursor)
    }

    pub(in crate::store::file_state) fn preflight(&self, activity: &Activity) -> CoreResult<()> {
        let Some((_, display)) = self
            .tasks
            .front()
            .filter(|(id, _)| id == &activity.task_activity)
        else {
            return Err(INVALID);
        };
        display.live.preflight(activity)
    }
}
