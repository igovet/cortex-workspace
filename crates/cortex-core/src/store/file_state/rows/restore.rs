//! Startup recovery reads the committed file-edit receipts from the selected generation.
use super::{column, scan_generation, Cell, Change};
use crate::store::file_state::generation;
use crate::{CoreError, CoreResult, Store};
use std::collections::BTreeMap;

pub struct PendingFileEdit {
    pub task: String,
    pub actor: String,
    pub request: String,
    pub result: String,
}

impl Store {
    pub fn pending_file_edits(&self) -> CoreResult<Vec<PendingFileEdit>> {
        let Some(state) = &self.file_state else {
            return self.read(|db| {
                Ok(db
                    .prepare(
                        "SELECT task_id,actor,request_key,result_json FROM runtime_requests
                     WHERE operation IN ('project_write','project_edit')
                     AND json_extract(result_json,'$.complete') IS NOT 1",
                    )?
                    .query_map([], |row| {
                        Ok(PendingFileEdit {
                            task: row.get(0)?,
                            actor: row.get(1)?,
                            request: row.get(2)?,
                            result: row.get(3)?,
                        })
                    })?
                    .collect::<Result<_, _>>()?)
            });
        };
        let _access = self.access()?;
        let root = self
            .key
            .root()
            .to_str()
            .ok_or(CoreError::Refused("invalid_project"))?;
        let replica = state
            .replica
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?;
        let id = generation(&replica.selector)?;
        // Apply the same SQLite scalar semantics, including JSON true and numeric 1.
        // Defer malformed JSON until the final rows: later commits may replace it.
        let mut complete = replica.selector.prepare(
            "SELECT CASE WHEN json_valid(?1,2) THEN json_extract(?1,'$.complete') IS 1 END",
        )?;
        let mut pending = BTreeMap::new();
        let invalid = || CoreError::Refused("unsupported_storage");
        let mut insert = |pending: &mut BTreeMap<i64, (bool, PendingFileEdit)>,
                          columns: &[String],
                          row: &[Cell]|
         -> CoreResult<()> {
            let field = |name| {
                column(columns, name)
                    .and_then(|i| row.get(i))
                    .ok_or_else(invalid)
            };
            let text = |name| match field(name)? {
                Cell::Text(value) => Ok(value.as_str()),
                _ => Err(invalid()),
            };
            if !matches!(text("operation")?, "project_edit" | "project_write") {
                return Ok(());
            }
            let result = text("result_json")?;
            let done: Option<bool> = complete.query_row([result], |r| r.get(0))?;
            if done != Some(true) {
                let Cell::Integer(id) = field("rowid")? else {
                    return Err(invalid());
                };
                let receipt = PendingFileEdit {
                    task: text("task_id")?.into(),
                    actor: text("actor")?.into(),
                    request: text("request_key")?.into(),
                    result: result.into(),
                };
                if pending.insert(*id, (done.is_some(), receipt)).is_some() {
                    return Err(invalid());
                }
            }
            Ok(())
        };
        scan_generation(&self.key.directory(), &id, root, |change| {
            match change {
                Change::Reset => pending.clear(),
                Change::Row {
                    table: "runtime_requests",
                    columns,
                    row,
                } => insert(&mut pending, columns, row)?,
                Change::Delta {
                    table: "runtime_requests",
                    columns,
                    touched,
                    rows,
                } => {
                    for key in touched {
                        let [Cell::Integer(id)] = key.as_slice() else {
                            return Err(invalid());
                        };
                        pending.remove(id);
                    }
                    for row in rows {
                        insert(&mut pending, columns, row)?;
                    }
                }
                _ => {}
            }
            Ok(())
        })?;
        pending
            .into_values()
            .map(|(valid, row)| if valid { Ok(row) } else { Err(invalid()) })
            .collect()
    }
}

/// An unsettled command's task, actor, request key and optional command reference.
pub type OrphanCommand = (String, String, String, Option<String>);

/// An unsettled supervised command's task, actor, request key and raw receipt.
pub type PendingCommandHandle = (String, String, String, String);

/// One verified cursor for startup, handle reattachment and subsequent sweeps.
/// Completed output never enters this cache.
#[derive(Default)]
pub(in crate::store::file_state) struct RecoveryReader {
    generation: String,
    cursor: crate::store::file_state::log::Cursor,
    binding: super::binding::Binding,
    pending: BTreeMap<i64, CoreResult<PendingCommandHandle>>,
}

const COMMAND_OPERATIONS: &str = "operation IN ('command_run','outside_command','project_git')";
const COMMAND_SCOPE: &str =
    "(operation!='project_git' OR json_type(result_json,'$.checkout')='object')";
const UNSETTLED: &str = "json_extract(result_json,'$.settled') IS NOT 1";

fn enabled(value: &serde_json::Value) -> bool {
    value.as_bool() == Some(true) || value.as_f64() == Some(1.0)
}

impl Store {
    pub fn orphan_commands(&self) -> CoreResult<Vec<OrphanCommand>> {
        self.command_recovery_rows(
            "json_extract(result_json,'$.complete') IS NOT 1",
            "json_extract(result_json,'$.tool_call_ref')",
            |value, _| {
                if enabled(&value["complete"]) {
                    return Ok(None);
                }
                Ok(Some(match &value["tool_call_ref"] {
                    serde_json::Value::Null => None,
                    serde_json::Value::String(reference) => Some(reference.clone()),
                    _ => return Err(INVALID),
                }))
            },
        )
    }

    /// Only legacy unsupervised commands need a process observation at startup.
    /// A positive scan still requires revalidation in the settlement transaction.
    pub fn needs_command_observation(&self, supervisor_protocol: &str) -> CoreResult<bool> {
        if self.file_state.is_none() {
            return Ok(true);
        }
        let rows = self.command_recovery_rows("1", "1", |value, _| {
            Ok((!enabled(&value["complete"])
                && !value["handle"].is_object()
                && value["launch_protocol"] != supervisor_protocol
                && value["tool_call_ref"].is_string())
            .then_some(true))
        })?;
        Ok(!rows.is_empty())
    }

    pub fn pending_command_handles(&self) -> CoreResult<Vec<PendingCommandHandle>> {
        self.command_recovery_rows(
            "json_type(result_json,'$.handle')='object'",
            "result_json",
            |value, raw| Ok(value["handle"].is_object().then(|| raw.to_owned())),
        )
    }

    fn command_recovery_rows<T: rusqlite::types::FromSql>(
        &self,
        condition: &str,
        selected: &str,
        select: impl Fn(&serde_json::Value, &str) -> CoreResult<Option<T>>,
    ) -> CoreResult<Vec<(String, String, String, T)>> {
        let condition = format!("{COMMAND_SCOPE} AND {UNSETTLED} AND {condition}");
        let Some(state) = &self.file_state else {
            return self.read(|db| {
                Ok(db
                    .prepare(&format!(
                        "SELECT task_id,actor,request_key,{selected} FROM runtime_requests
                         WHERE {COMMAND_OPERATIONS} AND {condition} ORDER BY rowid"
                    ))?
                    .query_map([], |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                    })?
                    .collect::<Result<_, _>>()?)
            });
        };
        let _access = self.access()?;
        let root = self
            .key
            .root()
            .to_str()
            .ok_or(CoreError::Refused("invalid_project"))?;
        let replica = state
            .replica
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?;
        let id = generation(&replica.selector)?;
        let reader = replica
            .shared
            .lock()
            .map_err(|_| INVALID)?
            .as_ref()
            .ok_or(INVALID)?
            .pending_commands
            .clone();
        drop(replica);
        let mut cache = reader.lock().map_err(|_| INVALID)?;
        let mut next = std::mem::take(&mut *cache);
        if next.generation != id {
            next = RecoveryReader {
                generation: id.clone(),
                ..Default::default()
            };
        }
        let pending = &mut next.pending;
        if let Some(cursor) = super::scan_changes(
            &self.key.directory(),
            &id,
            &next.cursor,
            &mut next.binding,
            |change| {
                let insert = |pending: &mut BTreeMap<_, _>, columns: &[String], row: &[Cell]| {
                    let operation = text_field(columns, row, "operation")?;
                    if !matches!(operation, "command_run" | "outside_command" | "project_git") {
                        return Ok(());
                    }
                    let result = text_field(columns, row, "result_json")?;
                    // Defer malformed-receipt errors until the committed tail. A
                    // superseding image or tombstone can retire this exact row.
                    let candidate = serde_json::from_str::<serde_json::Value>(result)
                        .map_err(|_| INVALID)
                        .and_then(|value| {
                            if enabled(&value["settled"])
                                || (operation == "project_git" && !value["checkout"].is_object())
                            {
                                return Ok(None);
                            }
                            if enabled(&value["complete"]) && !value["handle"].is_object() {
                                return Ok(None);
                            }
                            Ok(Some(result.to_owned()))
                        });
                    let Some(candidate) = candidate.transpose() else {
                        return Ok(());
                    };
                    let receipt = candidate.and_then(|value| {
                        Ok((
                            text_field(columns, row, "task_id")?.to_owned(),
                            text_field(columns, row, "actor")?.to_owned(),
                            text_field(columns, row, "request_key")?.to_owned(),
                            value,
                        ))
                    });
                    let key = integer_key(field(columns, row, "rowid")?)?;
                    if pending.insert(key, receipt).is_some() {
                        return Err(INVALID);
                    }
                    Ok(())
                };
                match change {
                    Change::Reset => pending.clear(),
                    Change::Row {
                        table: "runtime_requests",
                        columns,
                        row,
                    } => insert(pending, columns, row)?,
                    Change::Delta {
                        table: "runtime_requests",
                        columns,
                        touched,
                        rows,
                    } => {
                        // The visitor inserts only matching rows, so a touched key can
                        // legitimately be absent from the pending set.
                        for key in touched {
                            let [key] = key.as_slice() else {
                                return Err(INVALID);
                            };
                            pending.remove(&integer_key(key)?);
                        }
                        for row in rows {
                            insert(pending, columns, row)?;
                        }
                    }
                    _ => {}
                }
                Ok(())
            },
        )? {
            next.binding.validate(root)?;
            next.cursor.advance(cursor);
        }
        let mut output = Vec::new();
        let mut bytes = 0usize;
        for row in pending.values() {
            let (task, actor, key, raw) = row.as_ref().map_err(|_| INVALID)?;
            bytes = bytes.saturating_add(task.len() + actor.len() + key.len() + raw.len());
            if let Some(value) = select(&serde_json::from_str(raw)?, raw)? {
                output.push((task.clone(), actor.clone(), key.clone(), value));
            }
        }
        if bytes <= 512 * 1024 && pending.len() <= 256 {
            *cache = next;
        }
        Ok(output)
    }
}

const INVALID: CoreError = CoreError::Refused("unsupported_storage");

fn field<'a>(columns: &[String], row: &'a [Cell], name: &str) -> CoreResult<&'a Cell> {
    column(columns, name)
        .and_then(|i| row.get(i))
        .ok_or(INVALID)
}

fn text_field<'a>(columns: &[String], row: &'a [Cell], name: &str) -> CoreResult<&'a str> {
    match field(columns, row, name)? {
        Cell::Text(value) => Ok(value),
        _ => Err(INVALID),
    }
}

fn integer_key(key: &Cell) -> CoreResult<i64> {
    match key {
        Cell::Integer(value) => Ok(*value),
        _ => Err(INVALID),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::journal::tests::Scratch;
    use crate::{OpenMode, ProjectKey, StoreChannel};
    use std::time::Duration;

    #[test]
    fn startup_recovers_only_edits_still_open_at_the_committed_tail() -> CoreResult<()> {
        let project = Scratch::new();
        let key = ProjectKey::new(project.0.canonicalize()?, StoreChannel::Dev)?;
        let legacy = Store::open(key.clone(), OpenMode::Initialize)?;
        legacy.write(|tx| {
            tx.execute_batch(
                r#"INSERT INTO runtime_requests VALUES
                ('t','finished','actor','project_write','d','{"complete":false}'),
                ('t','deleted','actor','project_edit','d','{}'),
                ('t','other','actor','outside_command','d','{}');"#,
            )?;
            Ok(())
        })?;
        assert_eq!(legacy.pending_file_edits()?.len(), 2);
        drop(legacy);
        let store = Store::open_checked(
            key,
            OpenMode::Initialize,
            Duration::from_secs(2),
            Duration::from_secs(15),
            None,
            true,
        )?
        .unwrap();
        assert_eq!(store.pending_file_edits()?.len(), 2);
        store.write(|tx| {
            tx.execute_batch(r#"UPDATE runtime_requests SET result_json='{"complete":1}' WHERE request_key='finished';
                DELETE FROM runtime_requests WHERE request_key='deleted';
                INSERT INTO runtime_requests VALUES ('t','new','actor','project_edit','d','{"complete":"1"}');"#)?;
            Ok(())
        })?;
        let rows = store.pending_file_edits()?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].request, "new");
        Ok(())
    }
}
