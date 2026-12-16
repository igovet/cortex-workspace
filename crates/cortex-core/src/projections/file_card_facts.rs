use std::collections::{BTreeMap, HashMap};

use serde_json::Value;

/// Compact rows associated with a file-backed card snapshot. Every retained row
/// comes from the same committed cursor as the card it describes.
#[derive(Default)]
pub struct FileCardFacts {
    tables: HashMap<String, HashMap<String, BTreeMap<i64, Value>>>,
    projects: HashMap<String, String>,
    bindings: HashMap<String, String>,
}

impl FileCardFacts {
    pub fn rows(&self, table: &str, task: &str) -> impl DoubleEndedIterator<Item = &Value> + Clone {
        self.tables
            .get(table)
            .and_then(|tasks| tasks.get(task))
            .into_iter()
            .flat_map(BTreeMap::values)
    }

    pub fn task_project(&self, task: &str) -> Option<&str> {
        self.projects.get(task).map(String::as_str)
    }

    pub(crate) fn add_project(&mut self, task: &str, project: &str) {
        self.projects.insert(task.to_owned(), project.to_owned());
    }

    pub(super) fn workspace_task(&self, runtime: &str) -> Option<&str> {
        self.bindings.get(runtime).map(String::as_str)
    }

    pub(crate) fn add_binding(&mut self, runtime: &str, task: &str) {
        self.bindings.insert(runtime.to_owned(), task.to_owned());
    }

    pub(crate) fn set_rows(&mut self, table: String, rows: HashMap<String, BTreeMap<i64, Value>>) {
        self.tables.insert(table, rows);
    }
}
