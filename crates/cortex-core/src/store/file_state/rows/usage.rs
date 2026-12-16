//! Task-scoped usage records from one committed file generation.

use super::{Cell, Change, column, scan_generation};
use crate::{
    CoreError, CoreResult, Store,
    store::{OpenMode, ProjectKey, file_state},
};
use std::{
    collections::{BTreeMap, HashSet},
    path::Path,
    time::Duration,
};

const TABLE: &str = "usage_records";
const INVALID: CoreError = CoreError::Refused("unsupported_storage");

/// One committed engine usage record.
#[derive(Debug, PartialEq, Eq)]
pub struct CommittedUsage {
    pub id: String,
    pub attempt_id: Option<String>,
    pub engine_session_ref: String,
    pub call_sequence: i64,
    pub basis: String,
    pub tokens_json: String,
    pub stop_reason: Option<String>,
    pub failed: bool,
    pub created_at: String,
}

struct Row<'a>(&'a [String], &'a [Cell]);

impl Row<'_> {
    fn field(&self, name: &str) -> CoreResult<&Cell> {
        column(self.0, name)
            .and_then(|index| self.1.get(index))
            .ok_or(INVALID)
    }

    fn text(&self, name: &str) -> CoreResult<&str> {
        match self.field(name)? {
            Cell::Text(text) => Ok(text),
            _ => Err(INVALID),
        }
    }

    fn optional_text(&self, name: &str) -> CoreResult<Option<String>> {
        match self.field(name)? {
            Cell::Null => Ok(None),
            Cell::Text(text) => Ok(Some(text.clone())),
            _ => Err(INVALID),
        }
    }

    fn integer(&self, name: &str) -> CoreResult<i64> {
        match self.field(name)? {
            Cell::Integer(value) => Ok(*value),
            _ => Err(INVALID),
        }
    }
}

#[derive(Default)]
struct UsageRows(BTreeMap<i64, CommittedUsage>);

impl UsageRows {
    fn insert(&mut self, task: &str, row: Row<'_>) -> CoreResult<()> {
        if row.text("task_id")? != task {
            return Ok(());
        }
        let failed = match row.integer("failed")? {
            0 => false,
            1 => true,
            _ => return Err(INVALID),
        };
        let usage = CommittedUsage {
            id: row.text("id")?.to_owned(),
            attempt_id: row.optional_text("attempt_id")?,
            engine_session_ref: row.text("engine_session_ref")?.to_owned(),
            call_sequence: row.integer("call_sequence")?,
            basis: row.text("basis")?.to_owned(),
            tokens_json: row.text("tokens_json")?.to_owned(),
            stop_reason: row.optional_text("stop_reason")?,
            failed,
            created_at: row.text("created_at")?.to_owned(),
        };
        if self.0.insert(row.integer("rowid")?, usage).is_some() {
            return Err(INVALID);
        }
        Ok(())
    }

    fn observe(&mut self, task: &str, change: Change<'_>) -> CoreResult<()> {
        match change {
            Change::Reset => self.0.clear(),
            Change::Row {
                table: TABLE,
                columns,
                row,
            } => self.insert(task, Row(columns, row))?,
            Change::Delta {
                table: TABLE,
                columns,
                touched,
                rows,
            } => {
                for key in touched {
                    let [Cell::Integer(key)] = key.as_slice() else {
                        return Err(INVALID);
                    };
                    self.0.remove(key);
                }
                for row in rows {
                    self.insert(task, Row(columns, row))?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn materialized_usage(
    root: &Path,
    generation: &str,
    logical_root: &str,
    checkout: &str,
    task: &str,
) -> CoreResult<Vec<CommittedUsage>> {
    let mut usage = UsageRows::default();
    let (binding, _) = scan_generation(root, generation, logical_root, |change| {
        usage.observe(task, change)
    })?;
    if !binding.task_is_bound(task, checkout) {
        return Ok(Vec::new());
    }
    let mut records: Vec<_> = usage.0.into_values().collect();
    // Stable sort preserves rowid order when timestamps are equal.
    records.sort_by(|first, second| first.created_at.cmp(&second.created_at));
    let mut ids = HashSet::with_capacity(records.len());
    if records.iter().any(|record| !ids.insert(record.id.as_str())) {
        return Err(INVALID);
    }
    drop(ids);
    Ok(records)
}

impl Store {
    /// Read usage for a task in the selected checkout without opening the SQL
    /// projection. `None` selects the legacy SQL reader.
    pub fn materialized_usage(
        key: ProjectKey,
        task: &str,
    ) -> CoreResult<Option<Vec<CommittedUsage>>> {
        let selector = Self::open_selector(
            key,
            OpenMode::LiveReadOnly,
            Duration::from_secs(2),
            Duration::from_secs(15),
        )?;
        if selector.version != file_state::VERSION {
            return Ok(None);
        }
        let logical_root = selector
            .key
            .root()
            .to_str()
            .ok_or(CoreError::Refused("invalid_project"))?;
        let checkout = selector
            .key
            .checkout_root()
            .to_str()
            .ok_or(CoreError::Refused("invalid_project"))?;
        materialized_usage(
            &selector.key.directory(),
            &file_state::generation(&selector.db)?,
            logical_root,
            checkout,
            task,
        )
        .map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{
        file_state::{log, memory, rows::Catalog},
        journal::tests::Scratch,
    };

    #[test]
    fn cold_usage_tracks_committed_rows_and_checks_checkout() -> CoreResult<()> {
        let scratch = Scratch::new();
        let root = &scratch.0;
        let generation = uuid::Uuid::new_v4().simple().to_string();
        let db = memory()?;
        db.execute_batch(
            "INSERT INTO tasks VALUES ('task','/fixture','now'),('other','/linked','now');
             INSERT INTO workspace_checkout_roots VALUES ('/linked','/fixture');
             INSERT INTO usage_records (id,task_id,engine_session_ref,call_sequence,basis,created_at)
             VALUES ('first','task','engine:s',1,'unknown','t1'),
                    ('second','task','engine:s',2,'unknown','t1'),
                    ('unrelated','other','engine:s',1,'unknown','t1');",
        )?;
        let catalog = Catalog::load(&db)?;
        catalog.install(&db)?;
        let mut writer = log::create(root, &generation, &catalog.snapshot(&db)?)?;
        let read = |checkout| materialized_usage(root, &generation, "/fixture", checkout, "task");

        let before = read("/fixture")?;
        assert_eq!(
            before
                .iter()
                .map(|record| record.id.as_str())
                .collect::<Vec<_>>(),
            ["first", "second"],
        );
        assert!(read("/linked")?.is_empty());
        assert_eq!(before[0].attempt_id, None);
        assert_eq!(before[0].tokens_json, "{}");

        let tx = db.unchecked_transaction()?;
        tx.execute_batch(
            "INSERT INTO pending_deletions VALUES ('task');
             DELETE FROM usage_records WHERE id='first';
             DELETE FROM pending_deletions WHERE task_id='task';
             INSERT INTO usage_records
             (id,task_id,attempt_id,engine_session_ref,call_sequence,basis,tokens_json,stop_reason,failed,created_at)
             VALUES ('third','task','attempt','engine:s',3,'engine_reported','{\"totalTokens\":0}','ended',1,'t0');",
        )?;
        let delta = catalog.take(&tx)?;
        tx.rollback()?;
        log::append(root, &generation, &mut writer, &delta)?;

        let after = read("/fixture")?;
        assert_eq!(after[0].id, "third");
        assert_eq!(after[0].tokens_json, r#"{"totalTokens":0}"#);
        assert_eq!(after[0].attempt_id.as_deref(), Some("attempt"));
        assert_eq!(after[0].stop_reason.as_deref(), Some("ended"));
        assert!(after[0].failed);
        assert_eq!(after[1..], before[1..]);
        Ok(())
    }
}
