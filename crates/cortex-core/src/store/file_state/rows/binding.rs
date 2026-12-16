//! Project membership follows the latest committed task and checkout rows.
use super::{column, scan::scan_generation, Cell};
#[cfg(test)]
use super::{direct, direct_delta};
use crate::{error::refuse, CoreError, CoreResult};
#[cfg(test)]
use std::io::Read;
use std::{collections::HashMap, path::Path, sync::Arc};

const INVALID: CoreError = CoreError::Refused("unsupported_storage");

#[derive(Default)]
pub(in crate::store::file_state) struct Binding {
    tasks: HashMap<i64, (String, Arc<str>)>,
    // Most tasks share the main checkout. Do not retain a path allocation
    // per task, or a permanent interning table for deleted checkouts.
    recent_root: Option<Arc<str>>,
    checkouts: HashMap<i64, (String, String)>,
}

impl Binding {
    pub(super) fn insert(
        &mut self,
        table: &str,
        columns: &[String],
        row: &[Cell],
    ) -> CoreResult<()> {
        let field = |name| {
            column(columns, name)
                .and_then(|i| row.get(i))
                .ok_or(INVALID)
        };
        let string = |name| match field(name)? {
            Cell::Text(value) => Ok(value.clone()),
            _ => Err(INVALID),
        };
        let rowid = || match field("rowid")? {
            Cell::Integer(id) => Ok(*id),
            _ => Err(INVALID),
        };
        let duplicate = match table {
            "tasks" => {
                let Cell::Text(root) = field("project_root")? else {
                    return Err(INVALID);
                };
                let shared = match &self.recent_root {
                    Some(path) if path.as_ref() == root => Arc::clone(path),
                    _ => {
                        let path = Arc::<str>::from(root.as_str());
                        self.recent_root = Some(Arc::clone(&path));
                        path
                    }
                };
                self.tasks.insert(rowid()?, (string("id")?, shared)).is_some()
            }
            "workspace_checkout_roots" => self
                .checkouts
                .insert(
                    rowid()?,
                    (string("checkout_root")?, string("logical_root")?),
                )
                .is_some(),
            _ => false,
        };
        if duplicate {
            return Err(INVALID);
        }
        Ok(())
    }

    #[cfg(test)]
    fn snapshot(&mut self, reader: impl Read) -> CoreResult<()> {
        self.tasks.clear();
        self.checkouts.clear();
        direct::scan_snapshot(reader, |table, columns, row| {
            self.insert(table, columns, &row)
        })?;
        Ok(())
    }

    #[cfg(test)]
    fn delta(&mut self, bytes: &[u8]) -> CoreResult<()> {
        direct_delta::scan_delta(bytes, |table, columns, touched, rows| {
            self.apply_delta(table, columns, touched, rows)
        })?;
        Ok(())
    }

    pub(super) fn apply_delta(
        &mut self,
        table: &str,
        columns: &[String],
        touched: &[super::Record],
        rows: &[super::Record],
    ) -> CoreResult<()> {
        if !matches!(table, "tasks" | "workspace_checkout_roots") {
            return Ok(());
        }
        for key in touched {
            let [Cell::Integer(rowid)] = key.as_slice() else {
                return Err(INVALID);
            };
            if table == "tasks" {
                self.tasks.remove(rowid);
            } else {
                self.checkouts.remove(rowid);
            }
        }
        for row in rows {
            self.insert(table, columns, row)?;
        }
        Ok(())
    }

    pub(in crate::store::file_state) fn has_tasks(&self) -> bool {
        !self.tasks.is_empty()
    }

    pub(super) fn contains_task(&self, task_id: &str) -> bool {
        self.tasks.values().any(|(id, _)| id == task_id)
    }

    pub(in crate::store::file_state) fn task_is_bound(
        &self,
        task_id: &str,
        checkout: &str,
    ) -> bool {
        let mut roots = self
            .tasks
            .values()
            .filter_map(|(id, root)| (id == task_id).then_some(root.as_ref()));
        roots.next() == Some(checkout) && roots.next().is_none()
    }

    pub(in crate::store::file_state) fn validate(&self, root: &str) -> CoreResult<bool> {
        let mut linked = HashMap::with_capacity(self.checkouts.len());
        for (checkout, logical) in self.checkouts.values() {
            if linked.insert(checkout.as_str(), logical.as_str()).is_some() {
                return Err(INVALID);
            }
        }
        if self.tasks.values().any(|(_, task_root)| {
            task_root.as_ref() != root && linked.get(task_root.as_ref()).copied() != Some(root)
        }) {
            return refuse("project_storage_mismatch");
        }
        Ok(self.has_tasks())
    }
}

pub(in crate::store) fn validate_project_has_tasks(
    state_root: &Path,
    generation: &str,
    project_root: &str,
) -> CoreResult<bool> {
    let (binding, _) = scan_generation(state_root, generation, project_root, |_| Ok(()))?;
    Ok(binding.has_tasks())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn membership_applies_checkout_rebindings_and_task_deletions() -> CoreResult<()> {
        let mut state = Binding::default();
        state.snapshot(br#"{"snapshot":true,"tables":[{"name":"tasks","columns":["id","project_root","rowid"],"touched":[],"rows":[[{"text":"main"},{"text":"/main"},{"integer":1}],[{"text":"linked"},{"text":"/linked"},{"integer":2}]]},{"name":"workspace_checkout_roots","columns":["rowid","checkout_root","logical_root"],"touched":[],"rows":[[{"integer":1},{"text":"/linked"},{"text":"/main"}]]}],"sequences":null}"#.as_slice())?;
        assert!(state.validate("/main")?);
        assert!(state.task_is_bound("linked", "/linked"));
        assert!(!state.task_is_bound("linked", "/main"));
        state.delta(br#"{"snapshot":false,"tables":[{"name":"workspace_checkout_roots","columns":["rowid","checkout_root","logical_root"],"touched":[[{"integer":1}]],"rows":[[{"integer":1},{"text":"/linked"},{"text":"/other"}]]}],"sequences":null}"#)?;
        assert!(matches!(
            state.validate("/main"),
            Err(CoreError::Refused("project_storage_mismatch"))
        ));
        state.delta(br#"{"snapshot":false,"tables":[{"name":"tasks","columns":["project_root","rowid"],"touched":[[{"integer":2}]],"rows":[]}],"sequences":null}"#)?;
        assert!(state.validate("/main")?);
        assert!(!state.task_is_bound("linked", "/linked"));
        state.snapshot(br#"{"snapshot":true,"tables":[],"sequences":null}"#.as_slice())?;
        assert!(!state.validate("/main")?);
        Ok(())
    }
}
