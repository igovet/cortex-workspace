//! Task-scoped current plan and assignment locks from a committed generation.
use super::{binding::Binding, column, scan_changes, Cell, Change, Record};
use crate::store::file_state::log;
use crate::{CoreError, CoreResult, Store};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

const INVALID: CoreError = CoreError::Refused("unsupported_storage");

impl Store {
    /// Read the committed coordinator plan using the file-backed reader when
    /// available. Legacy stores still keep their authoritative rows in SQLite.
    pub fn current_plan(&self, task: &str) -> CoreResult<Value> {
        match self.file_plan(task)? {
            Some(plan) => Ok(plan),
            None => self.read(|db| Self::current_plan_in_transaction(db, task)),
        }
    }

    /// Read a plan inside the caller's existing transaction, where uncommitted
    /// changes may be visible.
    pub fn current_plan_in_transaction(db: &rusqlite::Connection, task: &str) -> CoreResult<Value> {
        let (state, revision, raw): (String, i64, Option<String>) = db.query_row(
            "SELECT state,revision,plan_json FROM runtime_tasks WHERE task_id=?",
            [task],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        render(&state, revision, raw.as_deref(), || {
            crate::lifecycle::plan::locked_execution_nodes(db, task, revision)
        })
    }
}

fn render<L: serde::Serialize>(
    state: &str,
    revision: i64,
    raw: Option<&str>,
    locked_nodes: impl FnOnce() -> CoreResult<L>,
) -> CoreResult<Value> {
    let mut result = json!({"state":state,"revision":revision,"plan":null});
    if let Some(raw) = raw {
        let plan = serde_json::from_str(raw)?;
        result["plan"] = crate::lifecycle::plan::steerable_plan(&plan)?;
        result["plan_digest"] = json!(crate::digest(raw.as_bytes()));
        result["locked_nodes"] = serde_json::to_value(locked_nodes()?)?;
    }
    Ok(result)
}

#[derive(Default)]
struct PlanRows {
    task: Option<(i64, String, i64, Option<String>)>,
    nodes: HashMap<i64, (i64, String, bool)>,
    assignments: HashMap<i64, (i64, String)>,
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
            Cell::Text(text) => Ok(text),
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

impl PlanRows {
    fn revision(&self) -> Option<i64> {
        self.task.as_ref().map(|(_, _, revision, _)| *revision)
    }

    fn insert(
        &mut self,
        task: &str,
        table: &str,
        fields: Fields<'_>,
        floor: Option<i64>,
    ) -> CoreResult<bool> {
        if !matches!(table, "runtime_tasks" | "runtime_nodes" | "runtime_events")
            || fields.text("task_id")? != task
        {
            return Ok(false);
        }
        let duplicate = match table {
            "runtime_tasks" => {
                let plan = match fields.get("plan_json")? {
                    Cell::Null => None,
                    Cell::Text(value) => Some(value.clone()),
                    _ => return Err(INVALID),
                };
                self.task
                    .replace((
                        fields.integer("rowid")?,
                        fields.text("state")?.to_owned(),
                        fields.integer("revision")?,
                        plan,
                    ))
                    .is_some()
            }
            "runtime_nodes" => {
                let revision = fields.integer("revision")?;
                if floor.is_some_and(|floor| revision < floor) {
                    return Ok(false);
                }
                let locked = fields.text("stage")? != "execution"
                    || fields.text("status")? != "pending"
                    || !matches!(fields.get("assignment_ref")?, Cell::Null)
                    || !matches!(fields.get("result_json")?, Cell::Null);
                self.nodes
                    .insert(
                        fields.integer("rowid")?,
                        (revision, fields.text("node_id")?.to_owned(), locked),
                    )
                    .is_some()
            }
            _ if fields.text("type")? == "ASSIGNMENT_CREATED" => {
                let payload: Value = serde_json::from_str(fields.text("payload_json")?)?;
                let revision = &payload["revision"];
                let node = &payload["node"];
                if revision.is_null() || node.is_null() {
                    return Ok(false);
                }
                // Refuse ambiguous legacy JSON types instead of losing a lock
                // through a different interpretation of SQLite column affinity.
                let revision = revision
                    .as_i64()
                    .or_else(|| revision.as_str()?.parse().ok())
                    .ok_or(INVALID)?;
                let node = node.as_str().ok_or(INVALID)?;
                if floor.is_some_and(|floor| revision < floor) {
                    return Ok(false);
                }
                self.assignments
                    .insert(fields.integer("id")?, (revision, node.to_owned()))
                    .is_some()
            }
            _ => return Ok(false),
        };
        if duplicate {
            return Err(INVALID);
        }
        Ok(true)
    }

    fn remove(&mut self, table: &str, touched: &[Record]) -> CoreResult<bool> {
        if !matches!(table, "runtime_tasks" | "runtime_nodes" | "runtime_events") {
            return Ok(false);
        }
        let mut dirty = false;
        for key in touched {
            let [Cell::Integer(key)] = key.as_slice() else {
                return Err(INVALID);
            };
            match table {
                "runtime_tasks" if self.task.as_ref().is_some_and(|t| t.0 == *key) => {
                    self.task = None;
                    dirty = true;
                }
                "runtime_nodes" => dirty |= self.nodes.remove(key).is_some(),
                "runtime_events" => dirty |= self.assignments.remove(key).is_some(),
                _ => {}
            }
        }
        Ok(dirty)
    }

    fn prune_before(&mut self, floor: i64) {
        self.nodes.retain(|_, (revision, ..)| *revision >= floor);
        self.assignments
            .retain(|_, (revision, _)| *revision >= floor);
        self.nodes.shrink_to_fit();
        self.assignments.shrink_to_fit();
    }

    fn value(&self) -> CoreResult<Value> {
        let (_, state, revision, raw) = self
            .task
            .as_ref()
            .ok_or(CoreError::Sql(rusqlite::Error::QueryReturnedNoRows))?;
        render(state, *revision, raw.as_deref(), || {
            let assignments: HashSet<_> = self
                .assignments
                .values()
                .filter(|(r, _)| r == revision)
                .map(|(_, node)| node)
                .collect();
            let locked: BTreeSet<_> = self
                .nodes
                .values()
                .filter(|(r, node, locked)| {
                    r == revision && (*locked || assignments.contains(node))
                })
                .map(|(_, node, _)| node)
                .collect();
            Ok(locked)
        })
    }
}

/// Keep this reader with the calling store. Reuse validates only newly committed records.
#[derive(Default)]
pub struct PlanReader {
    key: Option<(PathBuf, String, String, String)>,
    cursor: log::Cursor,
    binding: Binding,
    rows: PlanRows,
    floor: Option<i64>,
    rendered: Option<Value>,
}

impl PlanReader {
    pub(in crate::store) fn read(
        &mut self,
        root: &Path,
        generation: &str,
        checkout: &str,
        task: &str,
    ) -> CoreResult<Value> {
        if !self
            .key
            .as_ref()
            .is_some_and(|(r, g, c, t)| r == root && g == generation && c == checkout && t == task)
        {
            *self = Self::default();
            self.key = Some((
                root.to_owned(),
                generation.to_owned(),
                checkout.to_owned(),
                task.to_owned(),
            ));
        }
        let result = self.read_plan(root, generation, checkout, task);
        if result.is_err() {
            *self = Self::default();
        }
        result
    }

    fn read_plan(
        &mut self,
        root: &Path,
        generation: &str,
        checkout: &str,
        task: &str,
    ) -> CoreResult<Value> {
        self.refresh(root, generation, checkout, task)?;
        // A backward move can expose rows the incremental view discarded.
        // Rebuild once without a floor and take the latest committed revision
        // from that same replay.
        if self
            .rows
            .revision()
            .zip(self.floor)
            .is_some_and(|(r, floor)| r < floor)
        {
            self.floor = None;
            self.cursor = log::Cursor::default();
            self.refresh(root, generation, checkout, task)?;
        }
        let revision = self.rows.revision();
        if self.floor != revision {
            if let Some(revision) = revision {
                self.rows.prune_before(revision);
            }
            self.floor = revision;
        }
        if let Some(value) = &self.rendered {
            return Ok(value.clone());
        }
        let value = self.rows.value()?;
        self.rendered = Some(value.clone());
        Ok(value)
    }

    fn refresh(
        &mut self,
        root: &Path,
        generation: &str,
        checkout: &str,
        task: &str,
    ) -> CoreResult<()> {
        let mut dirty = false;
        let mut binding_dirty = false;
        let next = scan_changes(
            root,
            generation,
            &self.cursor,
            &mut self.binding,
            |change| {
                match change {
                    Change::Reset => {
                        self.rows = PlanRows::default();
                        dirty = true;
                        binding_dirty = true;
                    }
                    Change::Row {
                        table,
                        columns,
                        row,
                    } => {
                        dirty |= self
                            .rows
                            .insert(task, table, Fields(columns, row), self.floor)?
                    }
                    Change::Delta {
                        table,
                        columns,
                        touched,
                        rows,
                    } => {
                        binding_dirty |= matches!(table, "tasks" | "workspace_checkout_roots")
                            && (!touched.is_empty() || !rows.is_empty());
                        dirty |= self.rows.remove(table, touched)?;
                        for row in rows {
                            dirty |=
                                self.rows
                                    .insert(task, table, Fields(columns, row), self.floor)?;
                        }
                    }
                    Change::Activity(_) | Change::Sequences(_) => {}
                }
                Ok(())
            },
        )?;
        if binding_dirty {
            self.binding.validate(checkout)?;
        }
        if dirty {
            self.rendered = None;
        }
        match next {
            Some(next) => self.cursor.advance(next),
            None if self.cursor.position().0 == 0 => {
                return Err(CoreError::Refused("file_state_log_corrupt"));
            }
            None => {}
        }
        Ok(())
    }
}
