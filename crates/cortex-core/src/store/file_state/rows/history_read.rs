//! Indexed Workspace history from a verified file-state prefix.
use super::{
    binding::Binding, column, history_control::HistoryControl, history_metadata::HistoryMetadata,
    notifications::NotificationReader, scan_changes, Cell, Change,
};
use crate::store::{
    file_state::{generation, history_reclaim::copy_roots, log, scratch::Scratch},
    history_files::{index, Index, Table},
    journal, Store,
};
use crate::{CoreError, CoreResult};
use rusqlite::types::Value;
use std::{ops::Bound, path::Path, sync::Arc, time::Instant};

mod bindings;
mod timestamp;

const INVALID: CoreError = CoreError::Refused("unsupported_storage");
pub(crate) type HistorySource = (
    i64,
    String,
    Option<String>,
    Option<String>,
    String,
    Option<String>,
);

pub(crate) struct HistoryBinding<'a> {
    pub session: &'a str,
    pub runtime: &'a str,
    pub execution: &'a str,
    pub execution_version: i64,
    pub owner_epoch: i64,
    pub exact: bool,
}

impl Store {
    pub(crate) fn with_file_history<T>(
        &self,
        body: impl FnOnce(&FileHistory<'_>) -> CoreResult<T>,
    ) -> CoreResult<Option<T>> {
        self.read_file_history(true, body)
    }

    pub(crate) fn file_history_heads(
        &self,
        project: &str,
        actor: &str,
        through: i64,
        ids: &[&str],
    ) -> CoreResult<Option<Vec<workspace_protocol::read::HistoryHead>>> {
        use workspace_protocol::read::{HistoryHead, HISTORY_HEAD_LIMIT};
        if self.file_state.is_none() {
            return Ok(None);
        }
        if ids.is_empty() || ids.len() > HISTORY_HEAD_LIMIT {
            return Ok(Some(Vec::new()));
        }
        let heads = self.read_file_history(false, |file| {
            let (_, high, _) = file.position(project, actor)?;
            if high != through {
                return Ok(Vec::new());
            }
            let mut heads = Vec::with_capacity(ids.len());
            for id in ids {
                let binding = match file.binding(project, id) {
                    Ok(binding) if binding.exact && file.session_bound(&binding) => binding,
                    Ok(_) | Err(CoreError::Refused("not_found")) => continue,
                    Err(error) => return Err(error),
                };
                let Some(position) = file.maximum(binding.session)?.checked_add(1) else {
                    continue;
                };
                heads.push(HistoryHead {
                    task_id: (*id).into(),
                    execution_id: binding.execution.into(),
                    position: workspace_protocol::core::Version::new(position)
                        .map_err(CoreError::Refused)?,
                    questions_empty: file.control.questions_empty(binding.runtime),
                });
            }
            Ok(heads)
        })?;
        // A cold or busy history reader cannot delay a board notification
        // merely to produce its optional catch-up hint.
        Ok(Some(heads.unwrap_or_default()))
    }

    pub(in crate::store::file_state) fn reclaim_file_history(
        &self,
        minimum_growth: u64,
        deadline: Instant,
    ) -> CoreResult<()> {
        let Some(state) = self.file_state.as_ref() else {
            return Ok(());
        };
        let reader = {
            let Ok(replica) = state.replica.try_lock() else {
                return Ok(());
            };
            let Ok(shared) = replica.shared.try_lock() else {
                return Ok(());
            };
            let Some(position) = shared.as_ref() else {
                return Ok(());
            };
            Arc::clone(&position.history_reader)
        };
        let (source, original, candidate, file) = {
            let Ok(mut reader) = reader.try_lock() else {
                return Ok(());
            };
            let original = [reader.rows.transcript, reader.rows.updates];
            let Some(scratch) = reader.scratch.as_mut() else {
                return Ok(());
            };
            scratch.retry_retired()?;
            let source = scratch.index();
            let (baseline, bytes) = source.usage()?;
            if bytes < baseline.saturating_add(minimum_growth.max(baseline)) {
                return Ok(());
            }
            let Some((candidate, file)) = scratch.candidate()? else {
                return Ok(());
            };
            (source, original, candidate, file)
        };
        let next = Index::new(file)?;
        let Some(replacement) = copy_roots(&source, &next, original, deadline)? else {
            return Ok(());
        };
        if Instant::now() >= deadline {
            return Ok(());
        }
        let Ok(mut reader) = reader.try_lock() else {
            return Ok(());
        };
        let current = [reader.rows.transcript, reader.rows.updates];
        let Some(scratch) = reader.scratch.as_ref() else {
            return Ok(());
        };
        if current == original && Arc::ptr_eq(&source, &scratch.index()) {
            candidate.validate()?;
            source.replace(next, || Ok(()))?;
            [reader.rows.transcript, reader.rows.updates] = replacement;
            reader
                .scratch
                .as_mut()
                .expect("verified history scratch")
                .adopt(candidate)?;
        }
        Ok(())
    }

    fn read_file_history<T>(
        &self,
        refresh: bool,
        body: impl FnOnce(&FileHistory<'_>) -> CoreResult<T>,
    ) -> CoreResult<Option<T>> {
        let Some(state) = self.file_state.as_ref() else {
            return Ok(None);
        };
        let _access = self.access()?;
        let (shared, id) = {
            let replica = state.replica.lock().map_err(|_| INVALID)?;
            (replica.shared.clone(), generation(&replica.selector)?)
        };
        let reader = shared
            .lock()
            .map_err(|_| INVALID)?
            .as_ref()
            .ok_or(INVALID)?
            .history_reader
            .clone();
        let directory = self.key.directory();
        let project_root = self.key.root().to_str().ok_or(INVALID)?;
        let reader = if refresh {
            let mut reader = reader.lock().map_err(|_| INVALID)?;
            reader.refresh(&directory, &id, project_root)?;
            reader
        } else {
            let Ok(mut reader) = reader.try_lock() else {
                return Ok(None);
            };
            if reader.generation != id {
                return Ok(None);
            }
            reader.refresh(&directory, &id, project_root)?;
            reader
        };
        body(&FileHistory {
            reader: &reader,
            directory: &directory,
            checkout: self.key.checkout_root().to_str().ok_or(INVALID)?,
            control: &reader.control,
        })
        .map(Some)
    }
}

#[derive(Default)]
pub(in crate::store::file_state) struct HistoryReader {
    generation: String,
    binding: Binding,
    cursor: log::Cursor,
    scratch: Option<Scratch>,
    rows: HistoryRows,
    notifications: NotificationReader,
    bindings: bindings::Bindings,
    metadata: HistoryMetadata,
    control: HistoryControl,
}

impl HistoryReader {
    fn refresh(&mut self, directory: &Path, id: &str, root: &str) -> CoreResult<()> {
        if self.generation != id {
            *self = Self::default();
            self.generation = id.into();
        }
        let result = self.scan(directory, id, root);
        if result.is_err() {
            *self = Self::default();
        }
        result
    }

    fn scan(&mut self, directory: &Path, id: &str, root: &str) -> CoreResult<()> {
        let bootstrap = self.scratch.is_none();
        if bootstrap {
            self.scratch = Some(Scratch::history(directory)?);
        }
        let index = self.scratch.as_ref().ok_or(INVALID)?.index();
        if bootstrap {
            index.begin_bootstrap();
        }
        let next = scan_changes(directory, id, &self.cursor, &mut self.binding, |change| {
            self.rows.observe(&index, &change)?;
            self.bindings.observe(&change)?;
            self.metadata.observe(&change)?;
            self.control.observe(&change)?;
            self.notifications.observe(change)
        })?;
        match next {
            Some(next) => {
                self.binding.validate(root)?;
                self.cursor.advance(next);
            }
            None if bootstrap => return Err(CoreError::Refused("file_state_log_corrupt")),
            None => (),
        }
        if bootstrap {
            index.finish_bootstrap()?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct HistoryRows {
    transcript: u64,
    updates: u64,
    transcript_counter: i64,
}

impl HistoryRows {
    fn observe(&mut self, index: &Index, change: &Change<'_>) -> CoreResult<()> {
        match change {
            Change::Reset => *self = Self::default(),
            Change::Row {
                table,
                columns,
                row,
            } => self.insert(index, table, columns, row)?,
            Change::Delta {
                table,
                columns,
                touched,
                rows,
            } => {
                let root = match *table {
                    "host_transcript" => &mut self.transcript,
                    "host_updates" => &mut self.updates,
                    _ => return Ok(()),
                };
                for key in *touched {
                    let [Cell::Integer(key)] = key.as_slice() else {
                        return Err(INVALID);
                    };
                    *root = index.delete(*root, *key)?;
                }
                for row in *rows {
                    self.insert(index, table, columns, row)?;
                }
            }
            Change::Sequences(Some(sequences)) => {
                self.transcript_counter = sequences
                    .iter()
                    .find(|(_, name, _)| name == "host_transcript")
                    .map_or(0, |(_, _, seq)| *seq);
            }
            Change::Activity(activity) => {
                let mut key = index.max_id(self.updates)?.unwrap_or(0).max(0);
                for row in &activity.rows {
                    key = key.checked_add(1).ok_or(INVALID)?;
                    self.updates = index.insert(
                        self.updates,
                        Table::Updates,
                        key,
                        &[
                            Value::Text(row.session.clone()),
                            Value::Integer(row.seq),
                            Value::Text(row.body.clone()),
                            Value::Text(row.created.clone()),
                        ],
                    )?;
                }
                let mut key = index
                    .max_id(self.transcript)?
                    .unwrap_or(0)
                    .max(self.transcript_counter);
                for row in &activity.transcript {
                    key = key.checked_add(1).ok_or(INVALID)?;
                    self.transcript = index.insert(
                        self.transcript,
                        Table::Transcript,
                        key,
                        &[
                            Value::Integer(key),
                            Value::Text(row.session.clone()),
                            Value::Integer(row.seq),
                            Value::Text(row.kind.clone()),
                            Value::Text(row.text.clone()),
                            string_value(&row.attachments),
                            string_value(&row.message_id),
                            Value::Text(row.created.clone()),
                        ],
                    )?;
                    self.transcript_counter = key;
                }
            }
            Change::Sequences(None) => (),
        }
        Ok(())
    }

    fn insert(
        &mut self,
        index: &Index,
        table: &str,
        cols: &[String],
        row: &[Cell],
    ) -> CoreResult<()> {
        let (table, root, key, ordered) = match table {
            "host_transcript" => (
                Table::Transcript,
                &mut self.transcript,
                "id",
                &[
                    "id",
                    "session_id",
                    "seq",
                    "kind",
                    "text",
                    "attachments_json",
                    "message_id",
                    "created_at",
                ][..],
            ),
            "host_updates" => (
                Table::Updates,
                &mut self.updates,
                "rowid",
                &["session_id", "seq", "update_json", "created_at"][..],
            ),
            _ => return Ok(()),
        };
        let field = |name| column(cols, name).and_then(|i| row.get(i)).ok_or(INVALID);
        let Cell::Integer(id) = field(key)? else {
            return Err(INVALID);
        };
        let ordered = ordered
            .iter()
            .map(|name| {
                Ok(match field(name)? {
                    Cell::Integer(n) => Value::Integer(*n),
                    Cell::Text(text) => Value::Text(text.clone()),
                    Cell::Null => Value::Null,
                    _ => return Err(INVALID),
                })
            })
            .collect::<CoreResult<Vec<_>>>()?;
        *root = index.insert(*root, table, *id, &ordered)?;
        Ok(())
    }
}

fn string_value(text: &Option<String>) -> Value {
    text.as_ref()
        .map_or(Value::Null, |text| Value::Text(text.clone()))
}

pub(crate) struct FileHistory<'a> {
    reader: &'a HistoryReader,
    directory: &'a Path,
    checkout: &'a str,
    pub control: &'a HistoryControl,
}

impl FileHistory<'_> {
    pub(crate) fn position(&self, project: &str, actor: &str) -> CoreResult<(i64, i64, i64)> {
        self.reader
            .notifications
            .history_position(project, actor, self.checkout)
    }

    pub(crate) fn binding(&self, project: &str, task: &str) -> CoreResult<HistoryBinding<'_>> {
        self.reader.notifications.history_binding(project, task)
    }

    pub(crate) fn control_bound(&self, binding: &HistoryBinding<'_>) -> bool {
        self.reader.bindings.session_matches(self.checkout, binding)
            && self.reader.bindings.owner_matches(self.checkout, binding)
            && self.control.has_runtime_task(binding.runtime)
    }

    pub(crate) fn session_bound(&self, binding: &HistoryBinding<'_>) -> bool {
        self.reader.bindings.session_matches(self.checkout, binding)
    }

    pub(crate) fn legacy_position(&self, session: &str, at: &str) -> CoreResult<i64> {
        let now = chrono::Utc::now().timestamp_millis();
        let Some(at) = timestamp::julian_millis(at, now) else {
            return Ok(0);
        };
        for row in self.range(session, (Bound::Unbounded, Bound::Unbounded), None, true)? {
            let row = row?;
            if row.0 < 0 {
                break;
            }
            if timestamp::julian_millis(&row.4, now).is_some_and(|time| time <= at) {
                return row.0.checked_add(1).ok_or(INVALID);
            }
        }
        Ok(0)
    }

    pub(crate) fn metadata(&self) -> &HistoryMetadata {
        &self.reader.metadata
    }

    pub(crate) fn runtime_sessions<'a>(
        &'a self,
        runtime: &'a str,
    ) -> impl Iterator<Item = &'a str> {
        self.reader.notifications.history_sessions(runtime)
    }

    pub(crate) fn resolve(
        &self,
        session: &str,
        seq: i64,
        kind: &str,
        raw: String,
    ) -> CoreResult<String> {
        journal::resolve_in(self.directory, session, seq, kind, raw)
    }

    pub(crate) fn maximum(&self, session: &str) -> CoreResult<i64> {
        self.range(session, (Bound::Unbounded, Bound::Unbounded), None, true)?
            .next()
            .transpose()
            .map(|source| source.map_or(-1, |row| row.0))
    }

    pub(crate) fn transcript_range(
        &self,
        session: &str,
        seq: (Bound<i64>, Bound<i64>),
        ident: Option<&str>,
        descending: bool,
    ) -> CoreResult<impl Iterator<Item = CoreResult<HistorySource>> + use<>> {
        self.scan(self.reader.rows.transcript, session, seq, ident, descending)
    }

    pub(crate) fn updates_range(
        &self,
        session: &str,
        seq: (Bound<i64>, Bound<i64>),
        ident: Option<&str>,
        descending: bool,
    ) -> CoreResult<impl Iterator<Item = CoreResult<HistorySource>> + use<>> {
        self.scan(self.reader.rows.updates, session, seq, ident, descending)
    }

    pub(crate) fn range(
        &self,
        session: &str,
        seq: (Bound<i64>, Bound<i64>),
        ident: Option<&str>,
        descending: bool,
    ) -> CoreResult<impl Iterator<Item = CoreResult<HistorySource>> + use<>> {
        let mut transcript = self
            .transcript_range(session, seq, ident, descending)?
            .peekable();
        let mut updates = self
            .updates_range(session, seq, ident, descending)?
            .peekable();
        Ok(std::iter::from_fn(move || {
            match (transcript.peek(), updates.peek()) {
                (Some(Ok(text)), Some(Ok(update)))
                    if if descending {
                        text.0 > update.0
                    } else {
                        text.0 <= update.0
                    } =>
                {
                    transcript.next()
                }
                (Some(Err(_)), _) | (Some(_), None) => transcript.next(),
                (_, Some(_)) => updates.next(),
                (None, None) => None,
            }
        }))
    }

    fn scan(
        &self,
        root: u64,
        session: &str,
        seq: (Bound<i64>, Bound<i64>),
        ident: Option<&str>,
        descending: bool,
    ) -> CoreResult<impl Iterator<Item = CoreResult<HistorySource>> + use<>> {
        let mut cursor = self
            .reader
            .scratch
            .as_ref()
            .ok_or(INVALID)?
            .index()
            .cursor(
                root,
                index::Scan {
                    session: Some(session.to_owned()),
                    seq,
                    ident: ident.map(|id| {
                        (
                            Bound::Included(id.to_owned()),
                            Bound::Included(id.to_owned()),
                        )
                    }),
                    descending,
                    rowid: None,
                },
            )?;
        Ok(std::iter::from_fn(move || match cursor.next() {
            Ok(Some((_, cells))) => Some(source(cells)),
            Ok(None) => None,
            Err(error) => Some(Err(error)),
        }))
    }
}

fn source(cells: Vec<Value>) -> CoreResult<HistorySource> {
    // Match the index's canonical encodings, preserving transcript/update tie order in range().
    use Value::{Integer, Null, Text};
    let mut cells = cells.into_iter();
    match (cells.next(), cells.next(), cells.next(), cells.next()) {
        (Some(Text(_)), Some(Integer(seq)), Some(Text(raw)), Some(Text(at))) => {
            Ok((seq, "update".into(), None, Some(raw), at, None))
        }
        (Some(Integer(_)), Some(Text(_)), Some(Integer(seq)), Some(Text(kind))) => {
            let Some(Text(text)) = cells.next() else {
                return Err(INVALID);
            };
            cells.next(); // attachments do not enter the Workspace history row.
            let message = match cells.next() {
                Some(Null) => None,
                Some(Text(message)) => Some(message),
                _ => return Err(INVALID),
            };
            let Some(Text(at)) = cells.next() else {
                return Err(INVALID);
            };
            Ok((seq, kind, Some(text), None, at, message))
        }
        _ => Err(INVALID),
    }
}
