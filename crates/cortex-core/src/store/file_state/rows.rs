//! Transactional change capture for the in-memory projection. Triggers remember
//! only touched keys. Reading the final images at the end of the transaction
//! coalesces repeated edits and includes writes made by other triggers and FKs.
pub(super) mod assignments;
pub(super) mod binding;
pub(in crate::store) mod board;
pub(super) mod board_activity;
mod board_facts;
mod display_message;
pub(in crate::store) mod commands;
pub(in crate::store) mod command_policy;
pub(super) mod context;
pub(in crate::store) mod events;
pub(super) mod live;
pub(super) mod notifications;
pub(in crate::store) mod history_read;
pub(in crate::store) mod history_metadata;
pub(in crate::store) mod history_control;
pub(in crate::store) mod permissions;
pub(in crate::store) mod questions;
pub(super) mod restore;
mod startup_recovery;
pub(super) mod exit_watch;
pub(super) mod review;
pub(super) mod sessions;
pub(super) mod task_status;
pub(in crate::store) mod usage;
pub(in crate::store) use binding::validate_project_has_tasks;
mod direct;
mod publish;
pub(in crate::store) mod display;
mod direct_delta;
pub(super) mod draft;
pub(super) mod draft_keys;
mod draft_rows;
mod lookup;
pub(super) mod materialize;
pub(super) mod plan;
pub(in crate::store) mod receipt_write;
pub(in crate::store) mod report;
pub(in crate::store) mod report_create;
mod report_replay;
mod report_publish;
pub(in crate::store) use lookup::materialized_draft;
mod scan;
pub(in crate::store) mod session_tail;
pub(super) use scan::{scan_changes, scan_generation, Change};
#[cfg(test)]
mod verify_tests;
use crate::{error::refuse, CoreError, CoreResult};
use rusqlite::{
    params_from_iter,
    types::{ToSqlOutput, ValueRef},
    Connection, OptionalExtension, Row, Statement, ToSql,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};

const SESSION_TASK: &str = "SELECT CASE WHEN s.task_id IS NULL OR e.runtime_task_id IS NULL
                  OR s.task_id=e.runtime_task_id
                 THEN coalesce(s.task_id,e.runtime_task_id) END
     FROM main.acp_host_sessions s LEFT JOIN main.workspace_executions e
       ON e.acp_session_id=s.session_id WHERE s.session_id=?1";
const WORKSPACE_TASK: &str = "SELECT e.runtime_task_id FROM main.workspace_tasks t
     JOIN main.workspace_executions e ON e.execution_id=t.execution_id AND e.task_id=t.task_id
     WHERE t.task_id=?1";
const WORKSPACE_EXECUTION: &str =
    "SELECT runtime_task_id FROM main.workspace_executions WHERE execution_id=?1";
const REPORT_TASK: &str = "SELECT task_id FROM main.reports WHERE id=?1";

#[derive(Clone, Copy)]
enum Route {
    Owner(&'static str, Option<&'static str>),
    Outbox,
    OutboxState,
    Project,
    Unknown,
}

impl Route {
    fn for_table(name: &str, columns: &[String]) -> Self {
        match name {
            "workspace_executions" | "native_worktree_starts" => {
                Self::Owner("runtime_task_id", None)
            }
            // These rows belong to the task recording the offer or wait
            // event. The other task is the subject of that event.
            "peer_yields" => Self::Owner("holder_task", None),
            "peer_task_waits" => Self::Owner("waiter_task", None),
            "workspace_tasks"
            | "workspace_task_options"
            | "workspace_task_options_hot"
            | "workspace_starts" => Self::Owner("task_id", Some(WORKSPACE_TASK)),
            "workspace_outbox" => Self::Outbox,
            "workspace_outbox_state" => Self::OutboxState,
            "workspace_projects" => Self::Project,
            "tasks" => Self::Owner("id", None),
            "acp_host_sessions"
            | "host_transcript"
            | "host_updates"
            | "acp_session_access_defaults"
            | "acp_session_workspaces"
            | "history_jsonl_progress" => Self::Owner("session_id", Some(SESSION_TASK)),
            "editions" | "source_block_reads" => Self::Owner("report_id", Some(REPORT_TASK)),
            // Document receipts use the serialized (task, owner) pair as
            // their scope. The draft receipt also contains its Markdown.
            "deliveries" => Self::Owner(
                "scope",
                Some(
                    "SELECT id FROM main.tasks WHERE id=CASE WHEN json_valid(?1) THEN
                       CASE WHEN json_array_length(?1)=2 AND json_type(?1,'$[0]')='text'
                              AND json_type(?1,'$[1]')='text'
                            THEN json_extract(?1,'$[0]') END END",
                ),
            ),
            "report_provenance" => Self::Owner(
                "edition_sequence",
                Some(
                    "SELECT r.task_id FROM main.editions e JOIN main.reports r ON r.id=e.report_id
                 WHERE e.sequence=?1",
                ),
            ),
            "large_output_blocks" => Self::Owner(
                "output_id",
                Some("SELECT task_id FROM main.large_outputs WHERE id=?1"),
            ),
            "draft_revisions" => Self::Owner(
                "draft_id",
                Some("SELECT task_id FROM main.drafts WHERE id=?1"),
            ),
            "attempt_revisions" => Self::Owner(
                "attempt_id",
                Some(
                    "SELECT coalesce(
                       (SELECT task_id FROM main.attempt_effective_context WHERE attempt_id=?1),
                       (SELECT task_id FROM main.work_assignment_attempts WHERE attempt_id=?1),
                       (SELECT id FROM main.tasks WHERE id=substr(?1,10) AND ?1 LIKE 'baseline:%')
                     )",
                ),
            ),
            "binding_receipts" => Self::Owner(
                "thread_id",
                Some("SELECT task_id FROM main.thread_bindings WHERE thread_id=?1"),
            ),
            "delegation_effects" => Self::Owner(
                "idempotency_key",
                Some("SELECT task_id FROM main.delegation_provisioning WHERE idempotency_key=?1"),
            ),
            "work_requirement_revisions" => Self::Owner(
                "requirement_id",
                Some("SELECT task_id FROM main.work_requirements WHERE requirement_id=?1"),
            ),
            "external_job_poll_checkpoints" => Self::Owner(
                "event_id",
                Some("SELECT task_id FROM main.runtime_events WHERE id=?1"),
            ),
            "workspace_snapshot_lineage" => Self::Owner(
                "workspace_binding_id",
                Some("SELECT task_id FROM main.workspace_snapshots WHERE workspace_binding_id=?1"),
            ),
            _ if columns.iter().any(|column| column == "task_id") => Self::Owner("task_id", None),
            _ => Self::Unknown,
        }
    }

    // Final row images cannot show a prior owner at a reused key. Remember
    // ambiguity inside the transaction, including replacement deletes.
    fn ambiguity(self, table: &Table, event: &str) -> String {
        let changed = |column| format!("OLD.{0} IS NOT NEW.{0}", quote(column));
        let except = |ignored: &[&str]| {
            table
                .columns
                .iter()
                .filter(|column| !ignored.contains(&column.as_str()))
                .map(|column| changed(column))
                .collect::<Vec<_>>()
                .join(" OR ")
        };
        let condition = match (self, event) {
            (Self::Owner(column, _), "UPDATE") => match table.name.as_str() {
                "workspace_executions" => ["task_id", "runtime_task_id", "acp_session_id"]
                    .into_iter().map(changed).collect::<Vec<_>>().join(" OR "),
                "acp_host_sessions" => ["session_id", "task_id"]
                    .into_iter().map(changed).collect::<Vec<_>>().join(" OR "),
                "workspace_tasks" => ["task_id", "project_id", "execution_id"]
                    .into_iter().map(changed).collect::<Vec<_>>().join(" OR "),
                _ => changed(column),
            },
            (Self::Owner(column, lookup), "DELETE")
                if lookup.is_some() || !table.key.iter().any(|key| key == column) => "1".into(),
            (Self::Outbox, "DELETE") => 
                "OLD.sequence > coalesce((SELECT high_watermark-10000 FROM workspace_outbox_state
                 WHERE project_id=OLD.project_id),0)".into(),
            (Self::Outbox, "UPDATE") | (Self::Project | Self::OutboxState, "DELETE")
            | (Self::Project, "INSERT") => "1".into(),
            (Self::Project, "UPDATE") => format!(
                "({}) OR NEW.version IS NOT OLD.version+1", except(&["version"])
            ),
            (Self::OutboxState, "INSERT") => {
                "NEW.high_watermark IS NOT 0 OR NEW.retained_floor IS NOT 0".into()
            }
            (Self::OutboxState, "UPDATE") => format!(
                "({}) OR NEW.high_watermark NOT BETWEEN OLD.high_watermark AND OLD.high_watermark+1
                 OR (NEW.retained_floor IS NOT OLD.retained_floor
                     AND NEW.retained_floor IS NOT max(OLD.retained_floor,NEW.high_watermark-10000))",
                except(&["high_watermark", "retained_floor"])
            ),
            _ => return String::new(),
        };
        format!("UPDATE file_capture SET ambiguous=1 WHERE ambiguous=0 AND ({condition});")
    }
}

pub(super) fn column(columns: &[String], name: &str) -> Option<usize> {
    columns.iter().position(|column| column == name)
}

fn text(cell: &Cell) -> Option<&str> {
    match cell {
        Cell::Text(text) if !text.is_empty() => Some(text),
        _ => None,
    }
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum Identity<'a> {
    Text(&'a str),
    Integer(i64),
}

impl<'a> Identity<'a> {
    fn from_cell(cell: &'a Cell) -> Option<Self> {
        match cell {
            Cell::Integer(value) => Some(Self::Integer(*value)),
            _ => text(cell).map(Self::Text),
        }
    }
}

#[derive(Default)]
struct TaskRoute<'a> {
    task: Option<String>,
    lookups: HashMap<(&'static str, Identity<'a>), Option<String>>,
}

impl<'a> TaskRoute<'a> {
    fn resolve<'r>(
        &'r mut self,
        db: &Connection,
        value: &'a Cell,
        sql: Option<&'static str>,
    ) -> CoreResult<Option<&'r str>>
    where
        'a: 'r,
    {
        let task = if let Some(sql) = sql {
            let Some(identity) = Identity::from_cell(value) else {
                return Ok(None);
            };
            match self.lookups.entry((sql, identity)) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut().as_deref(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let result: Option<String> = db
                        .query_row(sql, [value], |row| row.get::<_, Option<String>>(0))
                        .optional()?
                        .flatten();
                    entry.insert(result).as_deref()
                }
            }
        } else {
            text(value)
        };
        Ok(task.filter(|task| !task.is_empty()))
    }

    fn include(
        &mut self,
        db: &Connection,
        value: &'a Cell,
        sql: Option<&'static str>,
    ) -> CoreResult<bool> {
        let existing = self.task.take();
        let Some(task) = self.resolve(db, value, sql)? else {
            return Ok(false);
        };
        if let Some(existing) = existing {
            let matches = existing == task;
            self.task = Some(existing);
            return Ok(matches);
        }
        self.task = Some(task.to_owned());
        Ok(true)
    }
}

const SNAPSHOT_BUFFER: usize = 64 * 1024;
const SNAPSHOT_START: &[u8] = br#"{"snapshot":true,"tables":["#;
const SNAPSHOT_SEQUENCES: &[u8] = br#"],"sequences":"#;

// Streaming can encounter a storage failure in the middle of a JSON value.
// Keep that distinct from malformed input.
fn snapshot_error(error: serde_json::Error) -> CoreError {
    if error.is_io() {
        CoreError::Io(error.into())
    } else {
        CoreError::Json(error)
    }
}

// Keep REAL bits (including infinities) and distinguish blobs from text even
// for SQLite TEXT that isn't valid UTF-8.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Cell {
    Null,
    Integer(i64),
    Real(u64),
    Text(String),
    RawText(Vec<u8>),
    Blob(Vec<u8>),
}

impl ToSql for Cell {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::Borrowed(match self {
            Self::Null => ValueRef::Null,
            Self::Integer(n) => ValueRef::Integer(*n),
            Self::Real(bits) => ValueRef::Real(f64::from_bits(*bits)),
            Self::Text(text) => ValueRef::Text(text.as_bytes()),
            Self::RawText(bytes) => ValueRef::Text(bytes),
            Self::Blob(bytes) => ValueRef::Blob(bytes),
        }))
    }
}

pub(super) type Record = Vec<Cell>;

fn record(row: &Row<'_>) -> rusqlite::Result<Record> {
    cells(row, 0..row.as_ref().column_count())
}

fn cells(row: &Row<'_>, columns: std::ops::Range<usize>) -> rusqlite::Result<Record> {
    columns
        .map(|column| {
            Ok(match row.get_ref(column)? {
                ValueRef::Null => Cell::Null,
                ValueRef::Integer(n) => Cell::Integer(n),
                ValueRef::Real(n) => Cell::Real(n.to_bits()),
                ValueRef::Text(bytes) => match std::str::from_utf8(bytes) {
                    Ok(text) => Cell::Text(text.to_owned()),
                    Err(_) => Cell::RawText(bytes.to_owned()),
                },
                ValueRef::Blob(bytes) => Cell::Blob(bytes.to_owned()),
            })
        })
        .collect()
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TableRows {
    name: String,
    columns: Vec<String>,
    touched: Vec<Record>,
    rows: Vec<Record>,
}

// Only known Workspace notifications and recorded receipts identify an
// owner. Project-wide invalidations, refusals and unbound receipts stay
// shared. Resolve the exact project binding, never infer it from ID syntax.
const WORKSPACE_OWNER: &str =
    "SELECT CASE WHEN t.execution_id IS NULL THEN 'workspace-draft:' || t.task_id
                 ELSE e.runtime_task_id END
     FROM main.workspace_tasks t
     LEFT JOIN main.workspace_executions e ON e.task_id=t.task_id AND e.execution_id=t.execution_id
     WHERE t.project_id=?1 AND t.task_id=coalesce(?2,(
       SELECT task_id FROM main.workspace_executions WHERE execution_id=?3))
       AND (?3 IS NULL OR e.execution_id=?3)";

fn workspace_owner(
    query: &mut Statement<'_>,
    change: &TableRows,
    row: &Record,
) -> CoreResult<Option<String>> {
    let field = |name| column(&change.columns, name).and_then(|i| text(&row[i]));
    let Some(project) = field("project_id") else {
        return Ok(None);
    };
    let receipt;
    let (task, execution) = if change.name == "workspace_outbox" {
        match field("kind") {
            Some("task") => (field("entity_id"), None),
            Some("execution" | "execution_history" | "execution_history_reset") => {
                (None, field("entity_id"))
            }
            _ => return Ok(None),
        }
    } else {
        let Some(
            operation @ ("tasks.start"
            | "tasks.create"
            | "tasks.close_unconfirmed"
            | "internal.workspace.task.proposal"),
        ) = field("operation")
        else {
            return Ok(None);
        };
        let Some(raw) = field("receipt_json") else {
            return Ok(None);
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
            return Ok(None);
        };
        receipt = value;
        match operation {
            "tasks.close_unconfirmed" => {
                let (Some(task), Some(exec)) =
                    (receipt["taskId"].as_str(), receipt["executionId"].as_str())
                else {
                    return Ok(None);
                };
                (Some(task), Some(exec))
            }
            "internal.workspace.task.proposal" => (receipt["task_id"].as_str(), None),
            _ if receipt["outcome"] != "recorded"
                || receipt["requestId"].as_str() != field("request_id") =>
            {
                return Ok(None)
            }
            "tasks.start" => (None, receipt["target"].as_str()),
            _ => (receipt["target"].as_str(), None),
        }
    };
    if task.is_none() && execution.is_none() {
        return Ok(None);
    }
    Ok(query
        .query_row((project, task, execution), |r| {
            r.get::<_, Option<String>>(0)
        })
        .optional()?
        .flatten())
}

// sqlite_sequence does not allow triggers. Keep its exact state, including
// high-water marks for deleted rows and unsuccessful INSERT OR IGNOREs.
pub(super) type Sequences = Option<Vec<(i64, String, i64)>>;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Batch {
    snapshot: bool,
    tables: Vec<TableRows>,
    sequences: Sequences,
}

pub(super) fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

pub(super) fn names(db: &Connection) -> CoreResult<Vec<String>> {
    Ok(table_list(db)?
        .into_iter()
        .map(|(name, _, _)| name)
        .collect())
}

fn table_list(db: &Connection) -> CoreResult<Vec<(String, bool, bool)>> {
    Ok(db
        .prepare(
            "SELECT name,wr,type='view' FROM pragma_table_list WHERE schema='main'
         AND (type='table' OR (type='view' AND name IN ('host_transcript','host_updates')))
         AND name NOT GLOB 'sqlite_*'
         AND name NOT IN ('format_history','file_state_marker','store_location')
         AND (name!='history_roots' OR 2!=(SELECT count(*) FROM main.sqlite_schema
              WHERE type='view' AND name IN ('host_transcript','host_updates'))) ORDER BY name",
        )?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<Result<_, _>>()?)
}

struct Table {
    name: String,
    columns: Vec<String>,
    key: Vec<String>,
    source: String,
    history_view: bool,
    lookup: String,
    delete: String,
    insert: String,
}

impl Table {
    // All identifiers used for replay come from the local schema. The serialized
    // names serve only to select and check a table from the local catalogue.
    fn load(
        info: &mut Statement<'_>,
        name: String,
        without_rowid: bool,
        history_view: bool,
    ) -> CoreResult<Self> {
        let mut columns = Vec::new();
        let mut primary = Vec::new();
        let mut rowid_alias = false;
        let mut rows = info.query([&name])?;
        while let Some(row) = rows.next()? {
            let column: String = row.get(0)?;
            let pk: i64 = row.get(1)?;
            if pk != 0 {
                primary.push((pk, column.clone()));
                rowid_alias |= row.get::<_, bool>(2)?;
            }
            columns.push(column);
        }
        // An INTEGER PRIMARY KEY without a separate primary index is already
        // the rowid. For other rowid tables preserve the implicit id as well.
        let key = if history_view && name == "host_transcript" {
            vec!["id".to_owned()]
        } else if without_rowid || (primary.len() == 1 && rowid_alias) {
            primary.sort_unstable();
            primary.into_iter().map(|(_, column)| column).collect()
        } else {
            if columns
                .iter()
                .any(|column| column.eq_ignore_ascii_case("rowid"))
            {
                return refuse("unsupported_storage");
            }
            columns.insert(0, "rowid".to_owned());
            vec!["rowid".to_owned()]
        };
        let table = quote(&name);
        let fields = columns
            .iter()
            .map(|c| quote(c))
            .collect::<Vec<_>>()
            .join(",");
        let params = vec!["?"; columns.len()].join(",");
        let predicate = key
            .iter()
            .map(|k| format!("{}=?", quote(k)))
            .collect::<Vec<_>>()
            .join(" AND ");
        // Keep the canonical snapshot and delta schema, including the implicit
        // update rowid. A view cannot expose that rowid without changing SELECT *.
        // Replay applies explicit identities directly while triggers are disabled.
        let (source, delete, insert) = if history_view {
            let order: &[&str] = match name.as_str() {
                "host_transcript" => &[
                    "id",
                    "session_id",
                    "seq",
                    "kind",
                    "text",
                    "attachments_json",
                    "message_id",
                    "created_at",
                ],
                "host_updates" => &["rowid", "session_id", "seq", "update_json", "created_at"],
                _ => return refuse("unsupported_storage"),
            };
            if order.len() != columns.len() {
                return refuse("unsupported_storage");
            }
            let args = order
                .iter()
                .map(|field| {
                    column(&columns, field)
                        .map(|i| format!("?{}", i + 1))
                        .ok_or(CoreError::Refused("unsupported_storage"))
                })
                .collect::<CoreResult<Vec<_>>>()?
                .join(",");
            (
                format!("cortex_{name}((SELECT root FROM main.history_roots WHERE name='{name}'))"),
                format!("UPDATE main.history_roots SET root=cortex_history_mutate(name,root,'DELETE',?1,NULL) WHERE name='{name}'"),
                format!("UPDATE main.history_roots SET root=cortex_history_mutate(name,root,'INSERT',NULL,{args}) WHERE name='{name}'"),
            )
        } else {
            (
                format!("main.{table}"),
                format!("DELETE FROM main.{table} WHERE {predicate}"),
                format!("INSERT INTO main.{table}({fields}) VALUES({params})"),
            )
        };
        Ok(Self {
            name,
            columns,
            key,
            lookup: format!("SELECT {fields} FROM {source} WHERE {predicate}"),
            source,
            history_view,
            delete,
            insert,
        })
    }

    fn capture(&self, db: &Connection) -> CoreResult<()> {
        if self.history_view {
            // Root updates and these key marks share the SQL savepoint, so a
            // failed statement cannot leak a pending history edit into a delta.
            db.execute_batch(
                "CREATE TEMP TRIGGER IF NOT EXISTS file_capture_history_roots
                 AFTER UPDATE ON main.history_roots
                 WHEN (SELECT replaying FROM file_capture)=0 BEGIN
                     INSERT INTO file_touched(tab,k0) SELECT NEW.name,NEW.previous
                         WHERE NEW.previous IS NOT NULL AND NEW.previous IS NOT NEW.touched;
                     INSERT INTO file_touched(tab,k0) VALUES(NEW.name,NEW.touched);
                     UPDATE file_capture SET ambiguous=1 WHERE ambiguous=0 AND NEW.ambiguous;
                 END;",
            )?;
            return Ok(());
        }
        let table = quote(&self.name);
        let literal = self.name.replace('\'', "''");
        let slots = slots(self.key.len());
        let key = |side: &str| {
            self.key
                .iter()
                .map(|k| format!("{side}.{}", quote(k)))
                .collect::<Vec<_>>()
                .join(",")
        };
        let mark = format!("INSERT INTO file_touched(tab,{slots})");
        let old = key("OLD");
        let new = key("NEW");
        let insert = format!("{mark} VALUES('{literal}',{new});");
        // Most UPDATEs retain their key. Log the old key separately only
        // when replay must also remove a row at a different address.
        let update =
            format!("{mark} SELECT '{literal}',{old} WHERE ({old}) IS NOT ({new});{insert}");
        let delete = format!("{mark} VALUES('{literal}',{old});");
        let route = Route::for_table(&self.name, &self.columns);
        for (event, body) in [("INSERT", insert), ("UPDATE", update), ("DELETE", delete)] {
            let ambiguity = route.ambiguity(self, event);
            let trigger = quote(&format!("file_capture_{}_{event}", self.name));
            db.execute_batch(&format!(
                "CREATE TEMP TRIGGER IF NOT EXISTS {trigger} AFTER {event} ON main.{table}
                 WHEN (SELECT replaying FROM file_capture)=0 BEGIN {body}{ambiguity} END;"
            ))?;
        }
        Ok(())
    }

    fn read(&self, db: &Connection, touched: Vec<Record>) -> CoreResult<TableRows> {
        let mut rows = Vec::new();
        let mut lookup = db.prepare(&self.lookup)?;
        for key in &touched {
            if let Some(row) = lookup.query_row(params_from_iter(key), record).optional()? {
                rows.push(row);
            }
        }
        Ok(TableRows {
            name: self.name.clone(),
            columns: self.columns.clone(),
            touched,
            rows,
        })
    }

    fn snapshot_query(&self) -> String {
        let fields = self
            .columns
            .iter()
            .map(|c| quote(c))
            .collect::<Vec<_>>()
            .join(",");
        let order = self
            .key
            .iter()
            .map(|k| quote(k))
            .collect::<Vec<_>>()
            .join(",");
        format!("SELECT {fields} FROM {} ORDER BY {order}", self.source)
    }

    fn snapshot_header(&self, output: &mut impl Write) -> CoreResult<()> {
        output.write_all(br#"{"name":"#)?;
        serde_json::to_writer(&mut *output, &self.name).map_err(snapshot_error)?;
        output.write_all(br#","columns":"#)?;
        serde_json::to_writer(&mut *output, &self.columns).map_err(snapshot_error)?;
        output.write_all(br#","touched":[],"rows":["#)?;
        Ok(())
    }

    fn append_snapshot(&self, db: &Connection, output: &mut impl Write) -> CoreResult<()> {
        self.snapshot_header(output)?;
        let mut query = db.prepare(&self.snapshot_query())?;
        for (index, row) in query.query_map([], record)?.enumerate() {
            if index != 0 {
                output.write_all(b",")?;
            }
            serde_json::to_writer(&mut *output, &row?).map_err(snapshot_error)?;
        }
        output.write_all(b"]}")?;
        Ok(())
    }

    fn write(&self, db: &Connection, change: &TableRows) -> CoreResult<()> {
        if self.columns != change.columns {
            return refuse("unsupported_storage");
        }
        // Clear all touched keys first. Even a swap of two UNIQUE values via a
        // temporary third value can then be replayed using only the final rows.
        if !change.touched.is_empty() {
            let mut delete = db.prepare(&self.delete)?;
            for key in &change.touched {
                if delete.execute(params_from_iter(key))? != 1 && self.history_view {
                    return refuse("unsupported_storage");
                }
            }
        }
        if !change.rows.is_empty() {
            let mut insert = db.prepare(&self.insert)?;
            for row in &change.rows {
                if insert.execute(params_from_iter(row))? != 1 && self.history_view {
                    return refuse("unsupported_storage");
                }
            }
        }
        Ok(())
    }
}

fn slots(n: usize) -> String {
    (0..n)
        .map(|i| format!("k{i}"))
        .collect::<Vec<_>>()
        .join(",")
}

#[cfg(test)]
pub(super) fn snapshot(db: &Connection) -> CoreResult<Vec<u8>> {
    Catalog::load(db)?.snapshot(db)
}

// Older format-12 stores can still contain these retired tables. Preserve
// their typed records separately: current projections have no consumers for
// them and must retain the exact same schema as existing format-13 readers.
pub(super) fn cutover_catalog(db: &Connection, root: &std::path::Path) -> CoreResult<Catalog> {
    use crate::store::{locks, migration};
    let mut live = Catalog::load(db)?;
    let expected = Catalog::load(&super::memory()?)?;
    let mut retired = Vec::new();
    let mut current = Vec::new();
    for table in live.tables {
        match table.name.as_str() {
            "access_mode_events"
            | "consent_requests"
            | "instruction_bundle_deliveries"
            | "instruction_bundles"
            | "session_skill_paths" => retired.push(table),
            _ => current.push(table),
        }
    }
    live.tables = current;
    if live.tables.len() != expected.tables.len()
        || live
            .tables
            .iter()
            .zip(&expected.tables)
            .any(|(a, b)| a.name != b.name || a.columns != b.columns || a.key != b.key)
    {
        return refuse("unsupported_storage");
    }
    if !retired.is_empty() {
        let mut bytes = Vec::new();
        for table in retired {
            table.append_snapshot(db, &mut bytes)?;
            bytes.push(b'\n');
        }
        let digest = crate::digest(&bytes);
        let path = root.join(format!("legacy-format12-{digest}.jsonl"));
        if !path.try_exists()? {
            let tmp = root.join(format!(".legacy-{}.tmp", uuid::Uuid::new_v4().simple()));
            let mut file = migration::create(&tmp)?;
            let result = (|| -> CoreResult<()> {
                file.write_all(&bytes)?;
                file.sync_all()?;
                std::fs::rename(&tmp, &path)?;
                Ok(())
            })();
            if result.is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
            result?;
        }
        locks::sync_directory(root)?;
        if migration::digest(&path)? != digest {
            return refuse("migration_integrity_failed");
        }
    }
    Ok(live)
}

/// One catalogue per projection, retained for as long as its fixed main schema.
/// The sorted vector serves both as the snapshot order and the replay allowlist.
pub(super) struct Catalog {
    tables: Vec<Table>,
    has_sequences: bool,
    touched_keys: String,
}

impl Catalog {
    pub(super) fn load(db: &Connection) -> CoreResult<Self> {
        // Reuse a single statement for all tables. Only primary keys can
        // possibly be rowid aliases, so only those need an index lookup.
        let mut info = db.prepare(
            "SELECT name,pk,
             CASE WHEN pk=1 THEN NOT EXISTS(
               SELECT 1 FROM pragma_index_list(?1,'main') WHERE origin='pk'
             ) ELSE 0 END
             FROM pragma_table_info(?1,'main') ORDER BY name",
        )?;
        let tables = table_list(db)?
            .into_iter()
            .map(|(name, wr, view)| Table::load(&mut info, name, wr, view))
            .collect::<CoreResult<Vec<_>>>()?;
        let slots = slots(tables.iter().map(|t| t.key.len()).max().unwrap_or(1));
        Ok(Self {
            tables,
            has_sequences: db.table_exists(Some("main"), "sqlite_sequence")?,
            touched_keys: format!(
                "SELECT DISTINCT tab,{slots} FROM temp.file_touched ORDER BY tab,{slots}"
            ),
        })
    }

    fn table(&self, name: &str) -> CoreResult<&Table> {
        self.tables
            .binary_search_by(|t| t.name.as_str().cmp(name))
            .map(|i| &self.tables[i])
            .map_err(|_| CoreError::Refused("unsupported_storage"))
    }

    fn sequences(&self, db: &Connection) -> CoreResult<Sequences> {
        if !self.has_sequences {
            return Ok(None);
        }
        Ok(Some(
            db.prepare("SELECT rowid,name,seq FROM main.sqlite_sequence ORDER BY rowid")?
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<Result<_, _>>()?,
        ))
    }

    pub(super) fn install(&self, db: &Connection) -> CoreResult<()> {
        let slots = slots(self.tables.iter().map(|t| t.key.len()).max().unwrap_or(1));
        // SQLite fires DELETE triggers for the losing row of a REPLACE only with
        // recursive triggers enabled. The TEMP log follows statement/savepoint rollback.
        db.execute_batch(&format!(
            "PRAGMA recursive_triggers=ON;
             CREATE TEMP TABLE IF NOT EXISTS file_touched(tab TEXT NOT NULL,{slots});
             CREATE TEMP TABLE IF NOT EXISTS file_capture(replaying INTEGER, sequences BLOB, ambiguous INTEGER);"
        ))?;
        db.execute(
            "INSERT INTO temp.file_capture SELECT 0,?,0
             WHERE NOT EXISTS(SELECT 1 FROM temp.file_capture)",
            [serde_json::to_vec(&self.sequences(db)?)?],
        )?;
        for table in &self.tables {
            table.capture(db)?;
        }
        Ok(())
    }

    pub(super) fn write_snapshot(
        &self,
        db: &Connection,
        output: &mut impl Write,
    ) -> CoreResult<()> {
        // Emit the same compact Batch and TableRows fields in declaration order.
        let mut writer = BufWriter::with_capacity(SNAPSHOT_BUFFER, output);
        writer.write_all(SNAPSHOT_START)?;
        for (index, table) in self.tables.iter().enumerate() {
            if index != 0 {
                writer.write_all(b",")?;
            }
            table.append_snapshot(db, &mut writer)?;
        }
        writer.write_all(SNAPSHOT_SEQUENCES)?;
        serde_json::to_writer(&mut writer, &self.sequences(db)?).map_err(snapshot_error)?;
        writer.write_all(b"}")?;
        writer.flush()?;
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn snapshot(&self, db: &Connection) -> CoreResult<Vec<u8>> {
        let mut bytes = Vec::new();
        self.write_snapshot(db, &mut bytes)?;
        Ok(bytes)
    }

    /// Drain *inside* the caller's write transaction. Rolling it back also undoes
    /// the drain and restores the previous sequence watermark.
    #[cfg(test)]
    pub(super) fn take(&self, db: &Connection) -> CoreResult<Vec<u8>> {
        self.take_routed(db).map(|(_, bytes)| bytes)
    }

    #[cfg(test)]
    pub(super) fn take_routed(&self, db: &Connection) -> CoreResult<(Option<String>, Vec<u8>)> {
        match self.drain(db)? {
            Some((task, batch)) => Ok((task, serde_json::to_vec(&batch)?)),
            None => Ok((None, Vec::new())),
        }
    }

    pub(super) fn capture(&self, db: &Connection, deltas: &mut super::Deltas) -> CoreResult<()> {
        let Some((task, mut batch)) = self.drain(db)? else {
            return Ok(());
        };
        if task.is_some() {
            return deltas.push(task, serde_json::to_vec(&batch)?);
        }
        // Keep all key removals together BEFORE inserting any task images.
        // Two tasks can swap UNIQUE values in this very transaction. Readers
        // apply the complete head under one transaction with FKs disabled.
        let mut owners = BTreeMap::<String, Vec<(usize, usize)>>::new();
        let mut route = TaskRoute::default();
        for (i, change) in batch.tables.iter().enumerate() {
            if matches!(
                change.name.as_str(),
                "workspace_requests" | "workspace_outbox"
            ) {
                let mut query = db.prepare(WORKSPACE_OWNER)?;
                for (j, row) in change.rows.iter().enumerate() {
                    if let Some(task) = workspace_owner(&mut query, change, row)? {
                        owners.entry(task).or_default().push((i, j));
                    }
                }
                continue;
            }
            let Route::Owner(name, lookup) = Route::for_table(&change.name, &change.columns) else {
                continue;
            };
            let Some(owner) = column(&change.columns, name) else {
                continue;
            };
            for (j, row) in change.rows.iter().enumerate() {
                let key = &row[owner];
                let task = match route.resolve(db, key, lookup)? {
                    Some(id) => id.to_owned(),
                    // Workspace drafts have no runtime identity before start.
                    None if lookup == Some(WORKSPACE_TASK) && change.name != "workspace_starts" => {
                        let Some(id) = text(key) else { continue };
                        format!("workspace-draft:{id}")
                    }
                    None if change.name == "native_worktree_starts"
                        && matches!(key, Cell::Null) =>
                    {
                        let Some(id) =
                            column(&change.columns, "draft_id").and_then(|i| text(&row[i]))
                        else {
                            continue;
                        };
                        format!("workspace-draft:{id}")
                    }
                    None => continue,
                };
                owners.entry(task).or_default().push((i, j));
            }
        }
        drop(route);
        if owners.is_empty() {
            return deltas.push(None, serde_json::to_vec(&batch)?);
        }
        // Stage each segment in catalogue order. Move large cells once and
        // reuse the final sequence counters required by format-13 readers.
        let first = deltas.parts.len();
        for (task, indices) in owners {
            let mut tables = Vec::<TableRows>::new();
            for (i, j) in indices {
                let source = &mut batch.tables[i];
                if tables.last().is_none_or(|t| t.name != source.name) {
                    tables.push(TableRows {
                        name: source.name.clone(),
                        columns: source.columns.clone(),
                        touched: Vec::new(),
                        rows: Vec::new(),
                    });
                }
                tables
                    .last_mut()
                    .unwrap()
                    .rows
                    .push(std::mem::take(&mut source.rows[j]));
            }
            let part = Batch {
                snapshot: false,
                tables,
                sequences: batch.sequences.clone(),
            };
            deltas.push(Some(task), serde_json::to_vec(&part)?)?;
        }
        for table in &mut batch.tables {
            table.rows.retain(|row| !row.is_empty());
        }
        deltas.push(None, serde_json::to_vec(&batch)?)?;
        deltas.parts[first..].rotate_right(1);
        Ok(())
    }

    pub(super) fn discard(&self, db: &Connection) -> CoreResult<()> {
        self.drain(db).map(drop)
    }

    fn drain(&self, db: &Connection) -> CoreResult<Option<(Option<String>, Batch)>> {
        let sequences = self.sequences(db)?;
        let encoded = serde_json::to_vec(&sequences)?;
        let (previous, ambiguous): (Vec<u8>, bool) = db.query_row(
            "SELECT sequences,ambiguous FROM temp.file_capture",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let changed = encoded != previous;
        // Sort and deduplicate all touched keys once. A scan per table is
        // especially wasteful when cascades modify many tables in one commit.
        let mut dirty = db.prepare(&self.touched_keys)?;
        let mut keys = dirty.query([])?;
        let mut groups = Vec::<(&Table, Vec<Record>)>::new();
        while let Some(row) = keys.next()? {
            let name = row.get_ref(0)?;
            if let Some((table, touched)) = groups
                .last_mut()
                .filter(|(table, _)| name == ValueRef::Text(table.name.as_bytes()))
            {
                touched.push(cells(row, 1..1 + table.key.len())?);
            } else {
                let table = self.table(&row.get::<_, String>(0)?)?;
                groups.push((table, vec![cells(row, 1..1 + table.key.len())?]));
            }
        }
        if groups.is_empty() && !changed {
            return Ok(None);
        }
        let tables = groups
            .into_iter()
            .map(|(table, keys)| table.read(db, keys))
            .collect::<CoreResult<_>>()?;
        let batch = Batch {
            snapshot: false,
            tables,
            sequences,
        };
        let route = if ambiguous {
            None
        } else {
            let previous: Sequences = if changed {
                serde_json::from_slice(&previous)?
            } else {
                None
            };
            self.route(db, &batch, previous.as_deref())?
        };
        if changed || ambiguous {
            db.execute(
                "UPDATE temp.file_capture SET sequences=?,ambiguous=0",
                [encoded],
            )?;
        }
        db.execute("DELETE FROM temp.file_touched", [])?;
        Ok(Some((route, batch)))
    }

    fn route(
        &self,
        db: &Connection,
        batch: &Batch,
        previous: Option<&[(i64, String, i64)]>,
    ) -> CoreResult<Option<String>> {
        if let Some(previous) = previous {
            let mut remaining = previous
                .iter()
                .map(|(id, name, seq)| ((id, name), seq))
                .collect::<HashMap<_, _>>();
            for (id, name, seq) in batch.sequences.iter().flatten() {
                if remaining.remove(&(id, name)) != Some(seq)
                    && batch
                        .tables
                        .binary_search_by(|change| change.name.cmp(name))
                        .is_err()
                {
                    return Ok(None);
                }
            }
            if !remaining.is_empty() {
                return Ok(None);
            }
        }
        let mut route = TaskRoute::default();
        let mut appended = HashMap::<&str, i64>::new();
        let mut projects = HashSet::new();
        let mut outbox_state = HashMap::new();
        let mut pruned_projects = HashSet::new();
        for change in &batch.tables {
            let table = self.table(&change.name)?;
            let index = |name| column(&change.columns, name);
            match Route::for_table(&change.name, &change.columns) {
                Route::Owner(name, lookup) => {
                    let Some(owner) = index(name) else {
                        return Ok(None);
                    };
                    for row in &change.rows {
                        if !route.include(db, &row[owner], lookup)? {
                            return Ok(None);
                        }
                    }
                    if change.rows.len() < change.touched.len() {
                        let Some(owner) = column(&table.key, name) else {
                            return Ok(None);
                        };
                        for key in &change.touched {
                            if !route.include(db, &key[owner], lookup)? {
                                return Ok(None);
                            }
                        }
                    }
                }
                Route::Outbox => {
                    let (Some(project), Some(sequence), Some(entity), Some(kind)) = (
                        index("project_id"),
                        index("sequence"),
                        index("entity_id"),
                        index("kind"),
                    ) else {
                        return Ok(None);
                    };
                    for row in &change.rows {
                        let lookup = match text(&row[kind]) {
                            Some("task") => WORKSPACE_TASK,
                            Some("execution" | "execution_history" | "execution_history_reset") => {
                                WORKSPACE_EXECUTION
                            }
                            _ => return Ok(None),
                        };
                        let (Some(project), Cell::Integer(sequence)) =
                            (text(&row[project]), &row[sequence])
                        else {
                            return Ok(None);
                        };
                        if !route.include(db, &row[entity], Some(lookup))? {
                            return Ok(None);
                        }
                        let latest = appended.entry(project).or_insert(*sequence);
                        *latest = (*latest).max(*sequence);
                    }
                    if change.rows.len() < change.touched.len() {
                        let Some(project) = column(&table.key, "project_id") else {
                            return Ok(None);
                        };
                        for key in &change.touched {
                            let Some(project) = text(&key[project]) else {
                                return Ok(None);
                            };
                            pruned_projects.insert(project);
                        }
                    }
                }
                Route::Project | Route::OutboxState => {
                    let Some(project) = index("project_id") else {
                        return Ok(None);
                    };
                    for row in &change.rows {
                        let Some(project) = text(&row[project]) else {
                            return Ok(None);
                        };
                        if change.name == "workspace_projects" {
                            projects.insert(project);
                        } else {
                            let Some(watermark) = index("high_watermark") else {
                                return Ok(None);
                            };
                            let Cell::Integer(watermark) = &row[watermark] else {
                                return Ok(None);
                            };
                            outbox_state.insert(project, *watermark);
                        }
                    }
                }
                Route::Unknown => return Ok(None),
            }
        }
        // A task notification may advance shared project versions and outbox
        // counters. Every such side effect must have a matching task event.
        if appended != outbox_state
            || projects
                .union(&pruned_projects)
                .any(|id| !appended.contains_key(id))
        {
            return Ok(None);
        }
        Ok(route.task)
    }

    /// Caller owns the transaction and disables foreign keys, main triggers and
    /// workspace notifications. Suppress our TEMP triggers too if already installed.
    pub(super) fn begin_replay(db: &Connection) -> CoreResult<bool> {
        let installed = db.table_exists(Some("temp"), "file_capture")?;
        if installed {
            db.execute("UPDATE temp.file_capture SET replaying=1", [])?;
        }
        Ok(installed)
    }

    fn finish_replay(db: &Connection, installed: bool, sequences: &Sequences) -> CoreResult<()> {
        if let Some(sequences) = sequences {
            restore_sequences(db, sequences)?;
        }
        if installed {
            db.execute(
                "UPDATE temp.file_capture SET replaying=0,sequences=?,ambiguous=0",
                [serde_json::to_vec(sequences)?],
            )?;
        }
        Ok(())
    }

    /// Compare the decoded snapshot directly with the frozen source, including
    /// SQLite storage classes and row IDs. Only one row from each side is live.
    pub(super) fn verify_snapshot(&self, db: &Connection, reader: impl Read) -> CoreResult<()> {
        let mut reader = BufReader::with_capacity(SNAPSHOT_BUFFER, reader);
        expect(&mut reader, SNAPSHOT_START)?;
        let mut header = Vec::new();
        for (index, table) in self.tables.iter().enumerate() {
            header.clear();
            if index != 0 {
                header.push(b',');
            }
            table.snapshot_header(&mut header)?;
            expect(&mut reader, &header)?;
            let mut query = db.prepare(&table.snapshot_query())?;
            for (position, row) in query.query_map([], record)?.enumerate() {
                if position != 0 {
                    expect(&mut reader, b",")?;
                }
                if row? != read_record(&mut reader)? {
                    return refuse("file_state_verification_failed");
                }
            }
            expect(&mut reader, b"]}")?;
        }
        expect(&mut reader, SNAPSHOT_SEQUENCES)?;
        let counters =
            Sequences::deserialize(&mut serde_json::Deserializer::from_reader(&mut reader))
                .map_err(snapshot_error)?;
        expect(&mut reader, b"}")?;
        if !reader.fill_buf()?.is_empty() || counters != self.sequences(db)? {
            return refuse("file_state_verification_failed");
        }
        Ok(())
    }

    /// Replay the writer's compact snapshot in catalogue order. Matching each
    /// header checks the exact table, columns and empty touched set. Only row
    /// values and sequence counters come from the file. The caller rolls back
    /// the entire replacement on any error, including a bad log digest.
    pub(super) fn apply_snapshot(&self, db: &Connection, reader: impl Read) -> CoreResult<()> {
        let mut reader = BufReader::with_capacity(SNAPSHOT_BUFFER, reader);
        expect(&mut reader, SNAPSHOT_START)?;
        let installed = Self::begin_replay(db)?;
        let mut header = Vec::new();
        for (index, table) in self.tables.iter().enumerate() {
            header.clear();
            if index != 0 {
                header.push(b',');
            }
            table.snapshot_header(&mut header)?;
            expect(&mut reader, &header)?;
            if table.history_view {
                if db.execute(
                    "UPDATE main.history_roots SET root=0 WHERE name=?",
                    [&table.name],
                )? != 1
                {
                    return refuse("unsupported_storage");
                }
            } else {
                db.execute(&format!("DELETE FROM main.{}", quote(&table.name)), [])?;
            }
            if reader.fill_buf()?.first() != Some(&b']') {
                let mut insert = db.prepare(&table.insert)?;
                loop {
                    if insert.execute(params_from_iter(read_record(&mut reader)?))? != 1
                        && table.history_view
                    {
                        return refuse("unsupported_storage");
                    }
                    if reader.fill_buf()?.first() != Some(&b',') {
                        break;
                    }
                    reader.consume(1);
                }
            }
            expect(&mut reader, b"]}")?;
        }
        expect(&mut reader, SNAPSHOT_SEQUENCES)?;
        let sequences =
            Sequences::deserialize(&mut serde_json::Deserializer::from_reader(&mut reader))
                .map_err(snapshot_error)?;
        expect(&mut reader, b"}")?;
        if !reader.fill_buf()?.is_empty() || sequences.is_some() != self.has_sequences {
            return refuse("unsupported_storage");
        }
        Self::finish_replay(db, installed, &sequences)
    }

    pub(super) fn apply(&self, db: &Connection, bytes: &[u8]) -> CoreResult<()> {
        if bytes.starts_with(SNAPSHOT_START) {
            return self.apply_snapshot(db, bytes);
        }
        let batch: Batch = serde_json::from_slice(bytes)?;
        if batch.snapshot
            || batch.sequences.is_some() != self.has_sequences
            || !batch
                .tables
                .windows(2)
                .all(|pair| pair[0].name < pair[1].name)
        {
            return refuse("unsupported_storage");
        }
        let installed = Self::begin_replay(db)?;
        for change in batch.tables {
            self.table(&change.name)?.write(db, &change)?;
        }
        Self::finish_replay(db, installed, &batch.sequences)
    }
}

// Decode directly from the buffered slice whenever it holds a complete row.
// A Record is a self-delimiting JSON array. For rows crossing a buffer boundary
// serde can retry from the unconsumed start without growing the input buffer.
fn read_record(reader: &mut impl BufRead) -> CoreResult<Record> {
    let mut rows = serde_json::Deserializer::from_slice(reader.fill_buf()?).into_iter::<Record>();
    if let Some(Ok(row)) = rows.next() {
        let len = rows.byte_offset();
        reader.consume(len);
        return Ok(row);
    }
    Record::deserialize(&mut serde_json::Deserializer::from_reader(reader)).map_err(snapshot_error)
}

fn expect(reader: &mut impl BufRead, mut expected: &[u8]) -> CoreResult<()> {
    while !expected.is_empty() {
        let bytes = reader.fill_buf()?;
        let n = bytes.len().min(expected.len());
        if n == 0 || bytes[..n] != expected[..n] {
            return refuse("unsupported_storage");
        }
        reader.consume(n);
        expected = &expected[n..];
    }
    Ok(())
}

// Explicit ids normally advance each sequence to exactly its recorded value.
// Avoid deleting and reinserting every sequence for every replayed commit.
// Gaps due to ignored inserts and deleted rows still require a full restore.
fn restore_sequences(db: &Connection, sequences: &[(i64, String, i64)]) -> CoreResult<()> {
    let mut statement =
        db.prepare("SELECT rowid,name,seq FROM main.sqlite_sequence ORDER BY rowid")?;
    let mut rows = statement.query([])?;
    let mut matching = true;
    for (rowid, name, seq) in sequences {
        let Some(row) = rows.next()? else {
            matching = false;
            break;
        };
        if row.get_ref(0)? != ValueRef::Integer(*rowid)
            || row.get_ref(1)? != ValueRef::Text(name.as_bytes())
            || row.get_ref(2)? != ValueRef::Integer(*seq)
        {
            matching = false;
            break;
        }
    }
    if matching && rows.next()?.is_none() {
        return Ok(());
    }
    drop(rows);
    db.execute("DELETE FROM main.sqlite_sequence", [])?;
    let mut insert =
        db.prepare("INSERT INTO main.sqlite_sequence(rowid,name,seq) VALUES(?,?,?)")?;
    for (rowid, name, seq) in sequences {
        insert.execute((rowid, name, seq))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_views_replay_legacy_ids_and_capture_rollback_and_new_deltas() -> CoreResult<()> {
        use super::super::{memory, project, scratch, scratch_db};
        let legacy = memory()?;
        legacy.execute_batch(
            "INSERT INTO acp_host_sessions VALUES ('s','/',NULL,'{}','{}','[]','now',NULL);
             INSERT INTO host_transcript(id,session_id,seq,kind,text,attachments_json,message_id,created_at)
               VALUES (7,'s',1,'user_message','hello','[]',NULL,'a'),
                      (42,'s',3,'agent_message','obsolete',NULL,'a:1','b');
             DELETE FROM host_transcript WHERE id=42;
             INSERT INTO host_updates(rowid,session_id,seq,update_json,created_at)
               VALUES (23,'s',2,'{}','c');",
        )?;
        let original = snapshot(&legacy)?;
        let root = crate::store::journal::tests::Scratch::new();
        let file = scratch::Scratch::new(&root.0)?;
        let db = scratch_db(&file, true)?;
        let catalog = Catalog::load(&db)?;
        assert!(catalog.table("host_updates")?.history_view);
        assert!(catalog.table("host_transcript")?.history_view);
        project(&db, |tx| catalog.apply_snapshot(tx, original.as_slice()))?;
        assert_eq!(catalog.snapshot(&db)?, original);
        catalog.install(&db)?;
        let tx = db.unchecked_transaction()?;
        tx.execute_batch(
            "SAVEPOINT cancelled;
             DELETE FROM host_updates WHERE session_id='s';
             INSERT INTO host_transcript(session_id,seq,kind,text,created_at)
               VALUES ('s',3,'agent_message','cancelled','d');
             ROLLBACK TO cancelled;
             RELEASE cancelled;",
        )?;
        assert!(catalog.take(&tx)?.is_empty());
        assert_eq!(catalog.snapshot(&tx)?, original);
        tx.execute_batch(
            "UPDATE host_updates SET update_json='{\"changed\":true}' WHERE session_id='s' AND seq=2;
             INSERT INTO host_transcript(session_id,seq,kind,text,created_at)
               VALUES ('s',3,'agent_message','accepted','e');",
        )?;
        assert_eq!(
            tx.query_row("SELECT id FROM host_transcript WHERE seq=3", [], |r| r
                .get::<_, i64>(0))?,
            43
        );
        let delta = catalog.take(&tx)?;
        assert!(!delta.is_empty());
        let updated = catalog.snapshot(&tx)?;
        tx.rollback()?;
        assert_eq!(catalog.snapshot(&db)?, original);
        project(&db, |tx| catalog.apply(tx, &delta))?;
        assert_eq!(catalog.snapshot(&db)?, updated);
        assert!(catalog.take(&db)?.is_empty());
        let old = Catalog::load(&legacy)?;
        project(&legacy, |tx| old.apply(tx, &delta))?;
        assert_eq!(old.snapshot(&legacy)?, updated);
        Ok(())
    }

    #[test]
    fn mixed_workspace_receipts_worktrees_and_peer_events_use_exact_task_bindings() -> CoreResult<()>
    {
        let mut db = super::super::memory()?;
        db.execute_batch(
            "INSERT INTO tasks VALUES ('runtime/α','/fixture','now'),('other','/fixture','now');
             INSERT INTO workspace_projects VALUES ('p','/fixture','owner','now',1);
             INSERT INTO workspace_tasks(task_id,project_id,description,execution_id,created_at)
                VALUES ('wt','p','started','exec','now'),('draft','p','pending',NULL,'now');
             INSERT INTO workspace_executions VALUES ('exec','wt','runtime/α','session',1,1,'now');",
        )?;
        let catalog = Catalog::load(&db)?;
        catalog.install(&db)?;
        let tx = db.transaction()?;
        tx.execute_batch(
            "INSERT INTO native_worktree_starts(project_id,actor_id,request_id,draft_id,draft_version,
                digest,intent_version,state,plan_json,runtime_task_id) VALUES
                ('p','owner','r1','wt',1,'digest',1,'bound','bound-plan','runtime/α'),
                ('p','owner','r2','draft',1,'digest',1,'pending','pending-plan',NULL);
             INSERT INTO peer_yields VALUES (1,'runtime/α','other','offered','offer-body');
             INSERT INTO peer_task_waits VALUES ('other','runtime/α',2,'terminal');
             INSERT INTO workspace_outbox VALUES
                ('p',1,'draft-notice','draft','task',1,'now','digest'),
                ('p',2,'execution-notice','exec','execution_history',1,'now','digest'),
                ('p',3,'project-notice','exec','unknown',1,'now','digest');
             INSERT INTO workspace_requests VALUES
                ('p','owner','r1','tasks.start','start-receipt',
                  json_object('target','exec','requestId','r1','outcome','recorded')),
                ('p','owner','r2','tasks.create','draft-receipt',
                  json_object('target','draft','requestId','r2','outcome','recorded')),
                ('p','owner','r3','tasks.close_unconfirmed','mismatched',
                  json_object('taskId','draft','executionId','exec')),
                ('p','owner','r4','tasks.start','malformed','{'),
                ('p','owner','r5','tasks.create','refused',
                  json_object('target','draft','requestId','r5','outcome','invalid_request'));",
        )?;
        let mut deltas = super::super::Deltas::default();
        deltas.drain(&catalog, &tx)?;
        let parts = deltas
            .iter()
            .map(|(key, bytes)| (key, std::str::from_utf8(bytes).unwrap()))
            .collect::<HashMap<_, _>>();
        assert_eq!(parts.len(), 4);
        for (owner, tokens) in [
            (
                Some("runtime/α"),
                &[
                    "bound-plan",
                    "offer-body",
                    "execution-notice",
                    "start-receipt",
                ][..],
            ),
            (
                Some("workspace-draft:draft"),
                &["pending-plan", "draft-notice", "draft-receipt"][..],
            ),
            (Some("other"), &["terminal"][..]),
            (
                None,
                &["project-notice", "mismatched", "malformed", "refused"][..],
            ),
        ] {
            for token in tokens {
                for (key, bytes) in &parts {
                    assert_eq!(bytes.contains(*token), *key == owner, "{token} in {key:?}");
                }
            }
        }
        tx.rollback()?;
        Ok(())
    }

    #[test]
    fn task_route_includes_session_history_and_workspace_invalidation() -> CoreResult<()> {
        let mut db = super::super::memory()?;
        db.execute_batch(
            "INSERT INTO tasks VALUES ('runtime','/fixture','now');
             INSERT INTO runtime_tasks(task_id,state,goal,created_at,updated_at)
                VALUES ('runtime','CREATED','goal','now','now');
             INSERT INTO workspace_projects VALUES ('p','/fixture','owner','now',1);
             INSERT INTO workspace_tasks(task_id,project_id,description,execution_id,created_at)
                VALUES ('task','p','description','execution','now');
             INSERT INTO workspace_executions VALUES ('execution','task','runtime','session',1,1,'now');
             INSERT INTO acp_host_sessions VALUES ('session','/fixture',NULL,'{}','{}','[]','now',NULL);
             INSERT INTO acp_host_sessions VALUES ('internal','/fixture','runtime','{}','{}','[]','now',NULL);",
        )?;
        crate::store::outbox::install(&mut db)?;
        let catalog = Catalog::load(&db)?;
        catalog.install(&db)?;
        let tx = db.transaction()?;
        tx.execute_batch(
            "INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at)
                VALUES ('runtime','USER_STEERING','owner','{}','now');
             INSERT INTO deliveries VALUES (json_array('runtime','worker'),'create_draft',
                'request','digest','content','{}');
             INSERT INTO host_transcript(session_id,seq,kind,text,created_at)
                VALUES ('session',1,'user_message','continue','now'),
                       ('internal',1,'user_message','continue','now');
             INSERT INTO host_updates VALUES ('session',2,'{}','now');",
        )?;
        let (task, bytes) = catalog.take_routed(&tx)?;
        assert_eq!(task.as_deref(), Some("runtime"));
        let batch: Batch = serde_json::from_slice(&bytes)?;
        assert!(batch
            .tables
            .iter()
            .any(|change| change.name == "workspace_outbox"));
        tx.commit()?;
        let tx = db.transaction()?;
        tx.execute_batch(
            "UPDATE runtime_tasks SET goal='next';
             UPDATE workspace_projects SET activated_by='other';",
        )?;
        assert_eq!(catalog.take_routed(&tx)?.0, None);
        tx.rollback()?;
        Ok(())
    }

    #[test]
    fn task_route_rejects_mixed_unknown_and_reassigned_rows() -> CoreResult<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE tasks(id TEXT PRIMARY KEY, label TEXT);
             CREATE TABLE runtime_events(id INTEGER PRIMARY KEY AUTOINCREMENT, task_id TEXT, detail TEXT UNIQUE);
             CREATE TABLE runtime_open_commands(task_id TEXT, start_id INTEGER,
                PRIMARY KEY(task_id,start_id)) WITHOUT ROWID;
             CREATE TABLE unscoped(id INTEGER PRIMARY KEY AUTOINCREMENT, label TEXT UNIQUE);
             INSERT INTO tasks VALUES ('alpha','a'),('beta','b');
             INSERT INTO runtime_events VALUES (1,'beta','old');
             INSERT INTO runtime_open_commands VALUES ('alpha',1);
             INSERT INTO unscoped VALUES (1,'global');",
        )?;
        let catalog = Catalog::load(&db)?;
        catalog.install(&db)?;
        for (sql, expected) in [
            (
                "INSERT INTO runtime_events(task_id,detail) VALUES ('alpha','new')",
                Some("alpha"),
            ),
            (
                "DELETE FROM runtime_open_commands WHERE task_id='alpha'",
                Some("alpha"),
            ),
            ("UPDATE tasks SET label='new'", None),
            (
                "UPDATE tasks SET label='new' WHERE id='alpha'; INSERT OR IGNORE INTO unscoped(label) VALUES ('global')",
                None,
            ),
            ("UPDATE runtime_events SET task_id='alpha' WHERE id=1", None),
            (
                "UPDATE runtime_events SET task_id='alpha' WHERE id=1; UPDATE runtime_events SET task_id='beta' WHERE id=1",
                None,
            ),
            (
                "INSERT OR REPLACE INTO runtime_events VALUES (1,'alpha','new')",
                None,
            ),
            ("DELETE FROM runtime_events WHERE id=1", None),
        ] {
            let tx = db.unchecked_transaction()?;
            tx.execute_batch(sql)?;
            let (task, bytes) = catalog.take_routed(&tx)?;
            assert_eq!(task.as_deref(), expected, "{sql}");
            assert!(!bytes.is_empty(), "{sql}");
            tx.rollback()?;
        }
        Ok(())
    }

    #[test]
    fn streamed_snapshot_matches_materialized_batch_bytes() -> CoreResult<()> {
        let db = Connection::open_in_memory()?;
        for sql in [
            "",
            r#"CREATE TABLE "empty""table"("a""b" TEXT);
               CREATE TABLE t(k TEXT PRIMARY KEY, b, v) WITHOUT ROWID;
               INSERT INTO t VALUES ('z',x'00FF',CAST(x'8081' AS TEXT)),
                                    ('a',NULL,'quoted "line"' || char(10) || 'λ');"#,
            "CREATE TABLE ids(id INTEGER PRIMARY KEY AUTOINCREMENT, v);
             INSERT INTO ids(v) VALUES (1e999),(-42);
             DELETE FROM ids WHERE id=2;",
        ] {
            db.execute_batch(sql)?;
            let catalog = Catalog::load(&db)?;
            let mut tables = Vec::new();
            for table in &catalog.tables {
                let rows = db
                    .prepare(&table.snapshot_query())?
                    .query_map([], record)?
                    .collect::<Result<_, _>>()?;
                tables.push(TableRows {
                    name: table.name.clone(),
                    columns: table.columns.clone(),
                    touched: Vec::new(),
                    rows,
                });
            }
            let expected = serde_json::to_vec(&Batch {
                snapshot: true,
                tables,
                sequences: catalog.sequences(&db)?,
            })?;
            assert_eq!(catalog.snapshot(&db)?, expected);
            let tx = db.unchecked_transaction()?;
            catalog.apply_snapshot(&tx, expected.as_slice())?;
            assert_eq!(catalog.snapshot(&tx)?, expected);
            tx.commit()?;
        }
        Ok(())
    }

    #[test]
    fn snapshot_row_decodes_across_every_buffer_split() -> CoreResult<()> {
        let mut bytes = serde_json::to_vec(&[
            Cell::Text("λ\n\"],[]\\".into()),
            Cell::Integer(i64::MIN),
            Cell::Blob(vec![0, 255]),
            Cell::Real(f64::NEG_INFINITY.to_bits()),
            Cell::Null,
        ])?;
        bytes.push(b',');
        for split in 1..bytes.len() {
            let mut reader = BufReader::new((&bytes[..split]).chain(&bytes[split..]));
            let row = read_record(&mut reader)?;
            assert_eq!(serde_json::to_vec(&row)?, bytes[..bytes.len() - 1]);
            assert_eq!(reader.fill_buf()?, b",");
        }
        Ok(())
    }

    #[test]
    fn snapshot_replays_before_reading_the_next_row() -> CoreResult<()> {
        struct Tail<'a> {
            db: &'a Connection,
            bytes: &'a [u8],
        }
        impl Read for Tail<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if !self.bytes.is_empty() {
                    // A reader that materializes the batch would reach the
                    // second row before it had inserted the first.
                    let value: String = self
                        .db
                        .query_row("SELECT v FROM t WHERE id=1", [], |r| r.get(0))
                        .unwrap();
                    assert_eq!(value, "first");
                }
                self.bytes.read(buf)
            }
        }
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, v);
             INSERT INTO t(v) VALUES('first'),(zeroblob(70000)),('deleted');
             DELETE FROM t WHERE id=3;",
        )?;
        let catalog = Catalog::load(&db)?;
        // The output fills up while serde is still writing the large blob.
        let mut full = &mut [0u8; 100][..];
        assert!(matches!(
            catalog.write_snapshot(&db, &mut full),
            Err(CoreError::Io(_))
        ));
        let bytes = catalog.snapshot(&db)?;
        let split = bytes.windows(3).position(|w| w == b"],[").unwrap() + 2;
        db.execute_batch("DELETE FROM t; INSERT INTO t(v) VALUES('old');")?;
        catalog.install(&db)?;
        let tx = db.unchecked_transaction()?;
        let tail = Tail {
            db: &tx,
            bytes: &bytes[split..],
        };
        catalog.apply_snapshot(&tx, (&bytes[..split]).chain(tail))?;
        tx.commit()?;
        assert_eq!(catalog.snapshot(&db)?, bytes);
        assert!(catalog.take(&db)?.is_empty());
        Ok(())
    }

    #[test]
    fn snapshot_rejects_bad_framing_and_rolls_back_partial_replay() -> CoreResult<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE a(id INTEGER PRIMARY KEY AUTOINCREMENT, v);
             CREATE TABLE b(v);
             INSERT INTO a(v) VALUES('new');",
        )?;
        let catalog = Catalog::load(&db)?;
        let json = String::from_utf8(catalog.snapshot(&db)?).unwrap();
        db.execute_batch("UPDATE a SET v='old'; INSERT INTO b VALUES('keep');")?;
        catalog.install(&db)?;
        let original = catalog.snapshot(&db)?;
        for bad in [
            json.replace("true", "false"),
            json.replace(r#""name":"b""#, r#""name":"a""#),
            json.replace(r#""columns":["rowid","v"]"#, r#""columns":["v"]"#),
            json.replace(r#""touched":[]"#, r#""touched":[[]]"#),
            json.replace(r#""rows":[]"#, r#""rows":[[]]"#),
            json.replace(r#"[[1,"a",1]]"#, "null"),
            json[..json.len() - 1].to_owned(),
            format!("{json}{{}}"),
        ] {
            assert_ne!(bad, json);
            let tx = db.unchecked_transaction()?;
            assert!(catalog.apply_snapshot(&tx, bad.as_bytes()).is_err());
            tx.rollback()?;
            assert_eq!(catalog.snapshot(&db)?, original);
            assert!(catalog.take(&db)?.is_empty());
        }
        Ok(())
    }

    #[test]
    fn unchanged_keys_and_sequences_avoid_redundant_writes() -> CoreResult<()> {
        let source = Connection::open_in_memory()?;
        let replica = Connection::open_in_memory()?;
        for db in [&source, &replica] {
            db.execute_batch(
                "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, v TEXT);
                 INSERT INTO t(v) VALUES('a');",
            )?;
        }
        let writer = Catalog::load(&source)?;
        let reader = Catalog::load(&replica)?;
        writer.install(&source)?;
        source.execute_batch("BEGIN; UPDATE t SET v='b';")?;
        assert_eq!(
            source.query_row("SELECT count(*) FROM temp.file_touched", [], |r| r
                .get::<_, i64>(0))?,
            1
        );
        let bytes = writer.take(&source)?;
        source.execute_batch("COMMIT")?;
        let before = replica.total_changes();
        replica.execute_batch("BEGIN")?;
        reader.apply(&replica, &bytes)?;
        replica.execute_batch("COMMIT")?;
        // The row was removed and reinserted. sqlite_sequence stayed intact.
        assert_eq!(replica.total_changes() - before, 2);
        assert_eq!(reader.snapshot(&replica)?, writer.snapshot(&source)?);
        Ok(())
    }

    #[test]
    fn replay_and_capture_reuse_the_projection_catalog() -> CoreResult<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        let mut db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE t(v TEXT)")?;
        let catalog = Catalog::load(&db)?;
        catalog.install(&db)?;
        db.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Read { table_name, .. } if table_name.starts_with("pragma_") => {
                Authorization::Deny
            }
            AuthAction::Pragma { .. } => Authorization::Deny,
            _ => Authorization::Allow,
        }))?;
        assert!(Catalog::load(&db).is_err());
        db.execute_batch("BEGIN; INSERT INTO t VALUES('saved')")?;
        let delta = catalog.take(&db)?;
        db.execute_batch("ROLLBACK; BEGIN")?;
        catalog.apply(&db, &delta)?;
        db.execute_batch("COMMIT")?;
        assert_eq!(
            db.query_row("SELECT v FROM t", [], |r| r.get::<_, String>(0))?,
            "saved"
        );
        assert!(catalog.take(&db)?.is_empty());
        Ok(())
    }

    #[test]
    fn snapshot_preserves_storage_classes_ids_and_local_metadata() -> CoreResult<()> {
        let source = Connection::open_in_memory()?;
        let replica = Connection::open_in_memory()?;
        for db in [&source, &replica] {
            db.execute_batch(
                "CREATE TABLE format_history(v);
                 CREATE TABLE store_location(v);
                 CREATE TABLE file_state_marker(v);",
            )?;
        }
        source.execute_batch(
            "CREATE TABLE example(k TEXT PRIMARY KEY, b, t, n, r, i);
             INSERT INTO example(rowid,k,b,t,n,r,i) VALUES
             (41,'k',x'00FF',CAST(x'8081' AS TEXT),NULL,1e999,9223372036854775807);
             INSERT INTO store_location VALUES('source');",
        )?;
        replica.execute_batch(
            "CREATE TABLE example(i, n, r, t, b, k TEXT PRIMARY KEY);
             INSERT INTO example(k) VALUES('seed');
             INSERT INTO store_location VALUES('local');
             BEGIN;",
        )?;
        let bytes = snapshot(&source)?;
        Catalog::load(&replica)?.apply(&replica, &bytes)?;
        replica.execute_batch("COMMIT")?;
        assert_eq!(snapshot(&replica)?, bytes);
        assert_eq!(
            replica.query_row("SELECT v FROM store_location", [], |row| row
                .get::<_, String>(0))?,
            "local"
        );
        let catalog = Catalog::load(&source)?;
        catalog.install(&source)?;
        source.execute_batch(
            "INSERT INTO file_state_marker VALUES(1);
             INSERT INTO format_history VALUES(2);
             DELETE FROM store_location;",
        )?;
        assert!(catalog.take(&source)?.is_empty());
        Ok(())
    }

    #[test]
    fn delta_captures_replacement_cascades_and_sequence_only_changes() -> CoreResult<()> {
        let source = Connection::open_in_memory()?;
        let replica = Connection::open_in_memory()?;
        for db in [&source, &replica] {
            db.execute_batch(
                "CREATE TABLE parent(id INTEGER PRIMARY KEY AUTOINCREMENT, code TEXT UNIQUE);
                 CREATE TABLE child(
                    id INTEGER REFERENCES parent(id) ON UPDATE CASCADE ON DELETE CASCADE,
                    part BLOB, value TEXT, PRIMARY KEY(part,id)
                 ) WITHOUT ROWID;
                 INSERT INTO parent(code) VALUES('a'),('b');
                 INSERT INTO child VALUES(1,x'FF','a'),(2,x'EE','b');",
            )?;
        }
        let writer = Catalog::load(&source)?;
        writer.install(&source)?;
        let reader = Catalog::load(&replica)?;
        reader.install(&replica)?;
        source.execute_batch("PRAGMA foreign_keys=ON")?;
        replica.execute_batch("PRAGMA foreign_keys=OFF")?;
        for sql in [
            "INSERT OR REPLACE INTO parent(code) VALUES('a');
             UPDATE parent SET id=10 WHERE code='b';
             UPDATE child SET part=x'00FF',value='updated';",
            "INSERT OR IGNORE INTO parent(code) VALUES('b');",
            "DELETE FROM parent WHERE id=10;",
        ] {
            source.execute_batch("BEGIN")?;
            source.execute_batch(sql)?;
            let bytes = writer.take(&source)?;
            assert!(!bytes.is_empty());
            source.execute_batch("COMMIT")?;
            replica.execute_batch("BEGIN")?;
            reader.apply(&replica, &bytes)?;
            replica.execute_batch("COMMIT")?;
            assert_eq!(reader.snapshot(&replica)?, writer.snapshot(&source)?);
            assert!(reader.take(&replica)?.is_empty());
            assert!(writer.take(&source)?.is_empty());
        }
        Ok(())
    }

    #[test]
    fn change_log_obeys_savepoints_and_transaction_rollback() -> CoreResult<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, v TEXT)")?;
        let catalog = Catalog::load(&db)?;
        catalog.install(&db)?;
        db.execute_batch(
            "BEGIN; SAVEPOINT edit; INSERT INTO t(v) VALUES('forgotten');
             ROLLBACK TO edit; RELEASE edit;",
        )?;
        assert!(catalog.take(&db)?.is_empty());
        db.execute_batch("INSERT INTO t(v) VALUES('once'); SAVEPOINT drain;")?;
        let bytes = catalog.take(&db)?;
        assert!(!bytes.is_empty());
        assert!(catalog.take(&db)?.is_empty());
        db.execute_batch("ROLLBACK TO drain; RELEASE drain;")?;
        assert_eq!(catalog.take(&db)?, bytes);
        db.execute_batch("ROLLBACK")?;
        assert!(catalog.take(&db)?.is_empty());
        Ok(())
    }

    #[test]
    fn file_identifiers_cannot_select_non_domain_tables_or_execute_sql() -> CoreResult<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE t(v); CREATE TABLE file_state_marker(v);")?;
        let catalog = Catalog::load(&db)?;
        let mut batch: Batch = serde_json::from_slice(&snapshot(&db)?)?;
        batch.tables.clear();
        assert!(catalog.apply(&db, &serde_json::to_vec(&batch)?).is_err());
        for name in ["file_state_marker", "t; DROP TABLE file_state_marker; --"] {
            let mut batch: Batch = serde_json::from_slice(&snapshot(&db)?)?;
            batch.snapshot = false;
            batch.tables[0].name = name.to_owned();
            db.execute_batch("BEGIN")?;
            assert!(catalog.apply(&db, &serde_json::to_vec(&batch)?).is_err());
            db.execute_batch("ROLLBACK")?;
            assert!(db.table_exists(Some("main"), "file_state_marker")?);
        }
        Ok(())
    }
}

// The format-13 catalogue sorts declared columns by name, with any
// implicit rowid first. Touched keys are independent of the value order.
impl TableRows {
    fn canonical(mut self) -> Self {
        let start = usize::from(self.columns.first().is_some_and(|c| c == "rowid"));
        for at in start..self.columns.len() {
            let next = (at..self.columns.len())
                .min_by_key(|&i| &self.columns[i])
                .unwrap();
            if next != at {
                self.columns.swap(at, next);
                for row in &mut self.rows {
                    row.swap(at, next);
                }
            }
        }
        self
    }
}
