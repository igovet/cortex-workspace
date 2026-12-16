//! A recovered supervisor polls this cursor for exactly one task and worker.
//! Drop the cursor with the supervisor. Never retain owner text or command output.
use super::{binding::Binding, column, scan_changes, Cell, Change, Record};
use crate::{
    access,
    lifecycle::steering,
    store::file_state::{generation, log},
    CoreError, CoreResult, Store,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};
const INVALID: CoreError = CoreError::Refused("unsupported_storage");

#[derive(Default)]
struct Facts {
    state: Option<(i64, String)>,
    modes: BTreeMap<i64, String>,
    stopped: BTreeSet<i64>,
    edits: BTreeMap<i64, (String, String, String)>,
}

impl Facts {
    fn insert(
        &mut self,
        task: &str,
        actor: &str,
        table: &str,
        columns: &[String],
        row: &[Cell],
    ) -> CoreResult<()> {
        let field = |key| column(columns, key).and_then(|i| row.get(i)).ok_or(INVALID);
        let text = |key| match field(key)? {
            Cell::Text(s) => Ok(s.as_str()),
            _ => Err(INVALID),
        };
        if text("task_id")? != task {
            return Ok(());
        }
        if table == "runtime_tasks" {
            let Cell::Integer(id) = field("rowid")? else {
                return Err(INVALID);
            };
            if self
                .state
                .replace((*id, text("state")?.to_owned()))
                .is_some()
            {
                return Err(INVALID);
            }
            return Ok(());
        }
        let Cell::Integer(id) = field("id")? else {
            return Err(INVALID);
        };
        let kind = text("type")?;
        let payload = || -> CoreResult<Value> { Ok(serde_json::from_str(text("payload_json")?)?) };
        match kind {
            "NATIVE_ACCESS_INITIALIZED" | "NATIVE_ACCESS_SWITCHED" => {
                self.modes
                    .insert(*id, payload()?["mode"].as_str().ok_or(INVALID)?.to_owned());
            }
            "WORKER_STOPPED_BY_COORDINATOR" if payload()?["worker_channel"] == actor => {
                self.stopped.insert(*id);
            }
            "USER_STEERING" | "OWNER_WRITE_ALLOWED" => {
                let v = payload()?;
                let record = json!({"deny_write":v["deny_write"],"allow_write":v["allow_write"],"path":v["path"]});
                self.edits
                    .insert(*id, (kind.to_owned(), record.to_string(), String::new()));
            }
            _ => {}
        }
        Ok(())
    }

    fn remove(&mut self, table: &str, touched: &[Record]) -> CoreResult<()> {
        for key in touched {
            let [Cell::Integer(id)] = key.as_slice() else {
                return Err(INVALID);
            };
            if table == "runtime_tasks" {
                if self.state.as_ref().is_some_and(|(key, _)| key == id) {
                    self.state = None;
                }
            } else {
                self.modes.remove(id);
                self.stopped.remove(id);
                self.edits.remove(id);
            }
        }
        Ok(())
    }
}

#[derive(Default)]
pub struct CommandPolicyWatch {
    identity: Option<(PathBuf, String, String, String)>,
    binding: Binding,
    cursor: log::Cursor,
    facts: Facts,
}

impl CommandPolicyWatch {
    pub fn read(
        &mut self,
        store: &Store,
        task: &str,
        actor: &str,
    ) -> CoreResult<(String, String, Vec<String>, bool)> {
        let Some(state) = &store.file_state else {
            return store.read(|db| Ok((
                db.query_row("SELECT state FROM runtime_tasks WHERE task_id=?", [task], |r|r.get(0))?,
                access::current(db,task)?,steering::write_denials(db,task)?,
                db.query_row("SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='WORKER_STOPPED_BY_COORDINATOR' AND json_extract(payload_json,'$.worker_channel')=?)", (task,actor), |r|r.get(0))?
            )));
        };
        let _access = store.access()?;
        let root = store.key.directory();
        let id = generation(&state.replica.lock().map_err(|_| INVALID)?.selector)?;
        if !self
            .identity
            .as_ref()
            .is_some_and(|(path, g, t, a)| path == &root && g == &id && t == task && a == actor)
        {
            *self = Self {
                identity: Some((root.clone(), id.clone(), task.to_owned(), actor.to_owned())),
                ..Self::default()
            };
        }
        let mut next = std::mem::take(self);
        let facts = &mut next.facts;
        if let Some(cursor) = scan_changes(&root, &id, &next.cursor, &mut next.binding, |change| {
            match change {
                Change::Reset => *facts = Facts::default(),
                Change::Row {
                    table,
                    columns,
                    row,
                } if matches!(table, "runtime_tasks" | "runtime_events") => {
                    facts.insert(task, actor, table, columns, row)?
                }
                Change::Delta {
                    table,
                    columns,
                    touched,
                    rows,
                } if matches!(table, "runtime_tasks" | "runtime_events") => {
                    facts.remove(table, touched)?;
                    for row in rows {
                        facts.insert(task, actor, table, columns, row)?;
                    }
                }
                _ => {}
            }
            Ok(())
        })? {
            next.binding
                .validate(store.key.root().to_str().ok_or(INVALID)?)?;
            next.cursor.advance(cursor);
        }
        let status = facts.state.as_ref().ok_or(INVALID)?.1.clone();
        let mode =
            access::normalize(facts.modes.last_key_value().map_or("", |(_, v)| v)).to_owned();
        let mut paths: Vec<_> = steering::denial_records_from_rows(facts.edits.values().cloned())?
            .into_iter()
            .map(|d| d.path)
            .collect();
        paths.sort();
        let stopped = !facts.stopped.is_empty();
        *self = next;
        Ok((status, mode, paths, stopped))
    }
}
