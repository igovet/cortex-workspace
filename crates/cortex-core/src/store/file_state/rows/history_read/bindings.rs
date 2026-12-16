use super::{column, Cell, Change, CoreResult, HistoryBinding, INVALID};
use std::collections::HashMap;

#[derive(Default)]
pub(super) struct Bindings {
    owners: Rows<i64>,
    tasks: Rows<String>,
    sessions: Rows<(String, Option<String>)>,
}

impl Bindings {
    pub(super) fn observe(&mut self, change: &Change<'_>) -> CoreResult<()> {
        match change {
            Change::Reset => *self = Self::default(),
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
                if !matches!(*table, "task_owners" | "tasks" | "acp_host_sessions") {
                    return Ok(());
                }
                for key in *touched {
                    let [Cell::Integer(key)] = key.as_slice() else {
                        return Err(INVALID);
                    };
                    match *table {
                        "task_owners" => self.owners.remove(*key),
                        "tasks" => self.tasks.remove(*key),
                        "acp_host_sessions" => self.sessions.remove(*key),
                        _ => unreachable!(),
                    }
                }
                for row in *rows {
                    self.insert(table, columns, row)?;
                }
            }
            _ => (),
        }
        Ok(())
    }

    fn insert(&mut self, table: &str, columns: &[String], row: &[Cell]) -> CoreResult<()> {
        let field = |name| {
            column(columns, name)
                .and_then(|i| row.get(i))
                .ok_or(INVALID)
        };
        let text = |name| match field(name)? {
            Cell::Text(text) => Ok(text.clone()),
            _ => Err(INVALID),
        };
        let number = |name| match field(name)? {
            Cell::Integer(value) => Ok(*value),
            _ => Err(INVALID),
        };
        match table {
            "task_owners" => {
                self.owners
                    .insert(number("rowid")?, text("task_id")?, number("epoch")?)
            }
            "tasks" => self
                .tasks
                .insert(number("rowid")?, text("id")?, text("project_root")?),
            "acp_host_sessions" => {
                let task = match field("task_id")? {
                    Cell::Null => None,
                    Cell::Text(task) => Some(task.clone()),
                    _ => return Err(INVALID),
                };
                self.sessions.insert(
                    number("rowid")?,
                    text("session_id")?,
                    (text("project_root")?, task),
                )
            }
            _ => Ok(()),
        }
    }

    pub(super) fn session_matches(&self, checkout: &str, binding: &HistoryBinding<'_>) -> bool {
        self.sessions
            .values
            .get(binding.session)
            .is_some_and(|(root, task)| {
                root == checkout && task.as_deref() == Some(binding.runtime)
            })
    }

    pub(super) fn owner_matches(&self, checkout: &str, binding: &HistoryBinding<'_>) -> bool {
        self.tasks
            .values
            .get(binding.runtime)
            .is_some_and(|root| root == checkout)
            && self.owners.values.get(binding.runtime) == Some(&binding.owner_epoch)
    }
}

struct Rows<T> {
    keys: HashMap<i64, String>,
    values: HashMap<String, T>,
}

impl<T> Default for Rows<T> {
    fn default() -> Self {
        Self {
            keys: HashMap::new(),
            values: HashMap::new(),
        }
    }
}

impl<T> Rows<T> {
    fn remove(&mut self, key: i64) {
        if let Some(id) = self.keys.remove(&key) {
            self.values.remove(&id);
        }
    }

    fn insert(&mut self, key: i64, id: String, data: T) -> CoreResult<()> {
        if self.keys.insert(key, id.clone()).is_some() || self.values.insert(id, data).is_some() {
            return Err(INVALID);
        }
        Ok(())
    }
}
