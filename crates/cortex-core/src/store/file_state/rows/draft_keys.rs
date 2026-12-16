//! Compact committed key metadata used to allocate materialized draft rows.
use super::{binding::Binding, column, scan_changes, Cell, Change, Record, Sequences};
use crate::store::file_state::log;
use crate::{CoreError, CoreResult};
use std::collections::BTreeMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};

const INVALID: CoreError = CoreError::Refused("unsupported_storage");

/// Removals can leave obsolete bits. A positive always requires the
/// ordinary materialization path to resolve the actual key.
#[derive(Default)]
struct SeenKeys(Vec<u64>);

impl SeenKeys {
    const WORDS: usize = 1 << 14;

    fn bits(key: impl Hash) -> impl Iterator<Item = (usize, u64)> {
        let mut hasher = DefaultHasher::new();
        key.hash(&mut hasher);
        let hash = hasher.finish();
        let stride = (hash >> 32) | 1;
        (0..4).map(move |i| {
            let bit = hash.wrapping_add(i * stride) as usize & (Self::WORDS * 64 - 1);
            (bit / 64, 1 << (bit % 64))
        })
    }

    fn insert(&mut self, key: impl Hash) {
        self.0.resize(Self::WORDS, 0);
        for (word, mask) in Self::bits(key) {
            self.0[word] |= mask;
        }
    }

    fn absent(&self, key: impl Hash) -> bool {
        self.0.is_empty() || Self::bits(key).any(|(word, mask)| self.0[word] & mask == 0)
    }
}

#[derive(Default)]
struct Keys {
    projects: BTreeMap<i64, Record>,
    task_bound: Option<i64>,
    task_bound_live: bool,
    request_bound: Option<i64>,
    option_bound: Option<i64>,
    hot_option_bound: Option<i64>,
    tasks: SeenKeys,
    requests: SeenKeys,
    sequences: Sequences,
    // Any deleted transcript row can overstate this bound. The normal
    // AUTOINCREMENT sequence still dominates it after deletions.
    transcript_bound: Option<i64>,
}

impl Keys {
    fn bound(&self, table: &str) -> Option<i64> {
        match table {
            "workspace_tasks" => self.task_bound,
            "workspace_requests" => self.request_bound,
            "workspace_task_options" => self.option_bound,
            "workspace_task_options_hot" => self.hot_option_bound,
            _ => None,
        }
    }

    fn observe_bound(bound: &mut Option<i64>, key: i64) {
        *bound = Some(bound.map_or(key, |previous| previous.max(key)));
    }

    fn insert(&mut self, table: &str, columns: &[String], row: &[Cell]) -> CoreResult<()> {
        let field = |name| {
            column(columns, name)
                .and_then(|i| row.get(i))
                .ok_or(INVALID)
        };
        let integer = |name| match field(name)? {
            Cell::Integer(value) => Ok(*value),
            _ => Err(INVALID),
        };
        let text = |name| match field(name)? {
            Cell::Text(value) => Ok(value.as_str()),
            _ => Err(INVALID),
        };
        match table {
            "workspace_projects" => {
                let key = integer("rowid")?;
                let record = vec![
                    Cell::Integer(key),
                    Cell::Text(text("project_id")?.to_owned()),
                    Cell::Text(text("project_root")?.to_owned()),
                    Cell::Text(text("activated_by")?.to_owned()),
                    Cell::Text(text("activated_at")?.to_owned()),
                    Cell::Integer(integer("version")?),
                ];
                if self.projects.insert(key, record).is_some() {
                    return Err(INVALID);
                }
            }
            "workspace_tasks" => {
                let key = integer("sequence")?;
                Self::observe_bound(&mut self.task_bound, key);
                self.task_bound_live |= self.task_bound == Some(key);
                self.tasks.insert(text("task_id")?);
            }
            "workspace_requests" => {
                Self::observe_bound(&mut self.request_bound, integer("rowid")?);
                self.requests
                    .insert((text("project_id")?, text("actor_id")?, text("request_id")?))
            }
            "workspace_task_options" => {
                Self::observe_bound(&mut self.option_bound, integer("rowid")?)
            }
            "workspace_task_options_hot" => {
                Self::observe_bound(&mut self.hot_option_bound, integer("rowid")?)
            }
            "host_transcript" => {
                Self::observe_bound(&mut self.transcript_bound, integer("id")?);
            }
            _ => {}
        }
        Ok(())
    }

    fn remove(&mut self, table: &str, touched: &[Record]) -> CoreResult<()> {
        if matches!(
            table,
            "workspace_projects"
                | "workspace_tasks"
                | "workspace_requests"
                | "workspace_task_options"
                | "workspace_task_options_hot"
        ) {
            for key in touched {
                let [Cell::Integer(key)] = key.as_slice() else {
                    return Err(INVALID);
                };
                if table == "workspace_projects" {
                    self.projects.remove(key);
                } else if table == "workspace_tasks" && self.task_bound == Some(*key) {
                    self.task_bound_live = false;
                }
            }
        }
        Ok(())
    }

    // Match the native activity replay's AUTOINCREMENT allocation. When
    // a manually lowered counter might expose an obsolete upper bound,
    // only a subsequent complete sequence record can establish it again.
    fn apply_transcript_activity(&mut self, count: usize) -> CoreResult<()> {
        let Some(sequences) = &mut self.sequences else {
            return Ok(());
        };
        let existing = sequences
            .iter()
            .position(|(_, name, _)| name == "host_transcript");
        let previous = existing.map_or(0, |i| sequences[i].2);
        if self.transcript_bound.is_some_and(|max| max > previous) {
            self.sequences = None;
            return Ok(());
        }
        let count = i64::try_from(count).map_err(|_| INVALID)?;
        let sequence = previous
            .max(self.transcript_bound.unwrap_or(0))
            .checked_add(count)
            .ok_or(INVALID)?;
        if let Some(i) = existing {
            if sequences[i + 1..]
                .iter()
                .any(|(_, name, _)| name == "host_transcript")
            {
                self.sequences = None;
                return Ok(());
            }
            sequences[i].2 = sequence;
        } else {
            let rowid = sequences
                .iter()
                .map(|(rowid, _, _)| *rowid)
                .max()
                .unwrap_or(0)
                .checked_add(1)
                .ok_or(INVALID)?;
            sequences.push((rowid, "host_transcript".into(), sequence));
        }
        self.transcript_bound = Some(sequence);
        Ok(())
    }
}

#[derive(Default)]
pub(in crate::store::file_state) struct DraftKeys {
    key: Option<(PathBuf, String, String)>,
    cursor: log::Cursor,
    binding: Binding,
    rows: Keys,
}

impl DraftKeys {
    pub(in crate::store::file_state) fn refresh(
        &mut self,
        root: &Path,
        id: &str,
        project_root: &str,
    ) -> CoreResult<()> {
        self.refresh_with(root, id, project_root, |_| Ok(()))
    }

    /// Visit the changes that supply the same sequence image as this refresh.
    /// The caller must discard its visitor state on error.
    pub(super) fn refresh_with(
        &mut self,
        root: &Path,
        id: &str,
        project_root: &str,
        visit: impl FnMut(Change<'_>) -> CoreResult<()>,
    ) -> CoreResult<()> {
        if !self
            .key
            .as_ref()
            .is_some_and(|(r, g, p)| r == root && g == id && p == project_root)
        {
            *self = Self::default();
            self.key = Some((root.to_owned(), id.to_owned(), project_root.to_owned()));
        }
        let result = self.scan(root, id, project_root, visit);
        if result.is_err() {
            *self = Self::default();
        }
        result
    }

    fn scan(
        &mut self,
        root: &Path,
        id: &str,
        project_root: &str,
        mut visit: impl FnMut(Change<'_>) -> CoreResult<()>,
    ) -> CoreResult<()> {
        let rows = &mut self.rows;
        let next = scan_changes(root, id, &self.cursor, &mut self.binding, |change| {
            match change {
                Change::Reset => *rows = Keys::default(),
                Change::Row {
                    table,
                    columns,
                    row,
                } => rows.insert(table, columns, row)?,
                Change::Delta {
                    table,
                    columns,
                    touched,
                    rows: changes,
                } => {
                    rows.remove(table, touched)?;
                    for row in changes {
                        rows.insert(table, columns, row)?;
                    }
                }
                Change::Sequences(Some(sequences)) => rows.sequences = Some(sequences.clone()),
                Change::Activity(activity) if !activity.transcript.is_empty() => {
                    rows.apply_transcript_activity(activity.transcript.len())?;
                }
                Change::Sequences(None) | Change::Activity(_) => {}
            }
            visit(change)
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

    pub(in crate::store::file_state) fn cursor(&self) -> &log::Cursor {
        &self.cursor
    }

    pub(in crate::store::file_state) fn project(&self, project: &str) -> Option<&Record> {
        let mut matches = self
            .rows
            .projects
            .values()
            .filter(|row| matches!(row.get(1), Some(Cell::Text(id)) if id == project));
        let result = matches.next()?;
        matches.next().is_none().then_some(result)
    }

    pub(in crate::store::file_state) fn max_key(&self, table: &str) -> Option<i64> {
        // The helper allocates above the observed rowids. SQLite can reuse
        // these internal keys after a delete, so the bound may stay higher
        // than the largest live rowid until the next complete snapshot.
        self.rows.bound(table)
    }

    pub(in crate::store::file_state) fn sequences(&self) -> &Sequences {
        // The visible task sequence must agree with AUTOINCREMENT. A removed
        // maximum normally remains covered by sqlite_sequence. A lowered
        // counter cannot establish the exact next allocation in that case.
        if !self.rows.task_bound_live
            && self.rows.task_bound.is_some_and(|bound| {
                self.rows
                    .sequences
                    .iter()
                    .flatten()
                    .find(|(_, name, _)| name == "workspace_tasks")
                    .map_or(0, |(_, _, seq)| *seq)
                    < bound
            })
        {
            return &None;
        }
        &self.rows.sequences
    }

    pub(in crate::store::file_state) fn task_absent(&self, task: &str) -> bool {
        self.rows.tasks.absent(task)
    }

    pub(in crate::store::file_state) fn request_absent(
        &self,
        project: &str,
        actor: &str,
        request: &str,
    ) -> bool {
        self.rows.requests.absent((project, actor, request))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draft_keys_keep_hidden_rowid_bounds_and_validate_task_counter() -> CoreResult<()> {
        let mut keys = DraftKeys::default();
        let rowid = ["rowid".into()];
        keys.rows
            .insert("workspace_task_options_hot", &rowid, &[Cell::Integer(8)])?;
        keys.rows
            .remove("workspace_task_options_hot", &[vec![Cell::Integer(8)]])?;
        keys.rows
            .insert("workspace_task_options_hot", &rowid, &[Cell::Integer(7)])?;
        assert_eq!(keys.max_key("workspace_task_options_hot"), Some(8));

        let task_columns = ["sequence".into(), "task_id".into()];
        keys.rows.insert(
            "workspace_tasks",
            &task_columns,
            &[Cell::Integer(9), Cell::Text("first".into())],
        )?;
        keys.rows
            .remove("workspace_tasks", &[vec![Cell::Integer(9)]])?;
        keys.rows.sequences = Some(vec![(1, "workspace_tasks".into(), 9)]);
        assert_eq!(keys.sequences(), &keys.rows.sequences);

        keys.rows.sequences = Some(vec![(1, "workspace_tasks".into(), 7)]);
        assert!(keys.sequences().is_none());
        keys.rows.insert(
            "workspace_tasks",
            &task_columns,
            &[Cell::Integer(10), Cell::Text("second".into())],
        )?;
        assert_eq!(keys.max_key("workspace_tasks"), Some(10));
        assert_eq!(keys.sequences(), &keys.rows.sequences);
        Ok(())
    }
}

impl crate::Store {
    /// Register the verified checkout once. A shared open may reuse another
    /// project ID for this root, but never a different actor's registration.
    pub fn activate_workspace_project(
        &self,
        project: &str,
        actor: &str,
        shared: bool,
    ) -> CoreResult<String> {
        use rusqlite::OptionalExtension;
        const CONFLICT: CoreError = CoreError::Refused("project_context_conflict");
        let root = self.key.checkout_root().to_str().ok_or(CONFLICT)?;
        let Some(state) = self.file_state.as_ref() else {
            return self.write(|db| {
                db.execute(
                    "INSERT OR IGNORE INTO workspace_projects VALUES (?,?,?,?,1)",
                    (project, root, actor, crate::now()),
                )?;
                db.query_row(
                    "SELECT project_id FROM workspace_projects
                    WHERE project_root=? AND activated_by=? AND (? OR project_id=?)",
                    (root, actor, shared, project),
                    |row| row.get(0),
                )
                .optional()?
                .ok_or(CONFLICT)
            });
        };
        let _access = self.access()?;
        let directory = self.key.directory();
        let checkout = self.key.root().to_str().ok_or(CONFLICT)?;
        let mut keys = DraftKeys::default();
        for _ in 0..8 {
            let id = {
                let replica = state.replica.lock().map_err(|_| INVALID)?;
                super::super::generation(&replica.selector)?
            };
            keys.refresh(&directory, &id, checkout)?;
            let projects = &keys.rows.projects;
            let mut matching = projects
                .values()
                .filter(|row| matches!(&row[2],Cell::Text(s) if s==root));
            if let Some(row) = matching.next() {
                let (Cell::Text(bound), Cell::Text(owner)) = (&row[1], &row[3]) else {
                    return Err(INVALID);
                };
                if matching.next().is_some() || owner != actor || (!shared && bound != project) {
                    return Err(CONFLICT);
                }
                return Ok(bound.clone());
            }
            if keys.project(project).is_some() {
                return Err(CONFLICT);
            }
            let key = projects
                .keys()
                .next_back()
                .copied()
                .unwrap_or(0)
                .checked_add(1)
                .ok_or(INVALID)?;
            let table = super::receipt_write::table(
                "workspace_projects",
                &[
                    "rowid",
                    "project_id",
                    "project_root",
                    "activated_by",
                    "activated_at",
                    "version",
                ],
                vec![],
                vec![vec![
                    Cell::Integer(key),
                    Cell::Text(project.into()),
                    Cell::Text(root.into()),
                    Cell::Text(actor.into()),
                    Cell::Text(crate::now()),
                    Cell::Integer(1),
                ]],
            );
            let delta = super::Batch {
                snapshot: false,
                tables: vec![table],
                sequences: keys.sequences().clone(),
            };
            if self.publish_file_change(&id, keys.cursor(), &delta)? {
                return Ok(project.to_owned());
            }
        }
        Err(CoreError::Refused("busy"))
    }
}
