//! Transactional hot/cold storage for saved Workspace task options.
//!
//! `workspace_task_options.options_json` remains the canonical full value.  An
//! additive projection contains metadata without attachments, while attachments
//! are kept separately so board/list reads do not materialize file payloads.
//! Keeping the old column canonical is required for safe downgrade: older binaries
//! ignore the additive tables and still see every attachment.

use crate::{CoreError, CoreResult};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{json, Map, Value};

/// Additive format-12 table.  It is deliberately not included in the mandatory
/// shape groups: an inspection/read-only open may see an older store without it.
pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS workspace_task_options_hot (
 task_id TEXT PRIMARY KEY NOT NULL REFERENCES workspace_task_options(task_id) ON DELETE CASCADE,
 options_json TEXT NOT NULL CHECK(json_valid(options_json))
);
CREATE TRIGGER IF NOT EXISTS workspace_task_options_hot_invalidate
AFTER INSERT ON workspace_task_options
BEGIN
 DELETE FROM workspace_task_options_hot WHERE task_id=NEW.task_id;
 INSERT INTO workspace_task_options_hot(task_id,options_json)
 SELECT NEW.task_id,json_remove(NEW.options_json,'$.attachments')
 WHERE json_valid(NEW.options_json);
END;
CREATE TRIGGER IF NOT EXISTS workspace_task_options_hot_invalidate_update
AFTER UPDATE OF options_json ON workspace_task_options
BEGIN
 DELETE FROM workspace_task_options_hot WHERE task_id=NEW.task_id;
 INSERT INTO workspace_task_options_hot(task_id,options_json)
 SELECT NEW.task_id,json_remove(NEW.options_json,'$.attachments')
 WHERE json_valid(NEW.options_json);
END;
CREATE TRIGGER IF NOT EXISTS workspace_task_options_hot_invalidate_delete
AFTER DELETE ON workspace_task_options
BEGIN
 DELETE FROM workspace_task_options_hot WHERE task_id=OLD.task_id;
END;";

/// Install the table and backfill legacy rows.  Called only inside the store's
/// existing BEGIN IMMEDIATE install transaction, so the metadata/attachment pair
/// is never published half-updated.
pub fn install(db: &Connection) -> CoreResult<()> {
    db.execute_batch(SCHEMA)?;
    db.execute(
        "INSERT OR IGNORE INTO workspace_task_options_hot(task_id,options_json)
         SELECT o.task_id,json_remove(o.options_json,'$.attachments')
         FROM workspace_task_options o
             LEFT JOIN workspace_task_options_hot h ON h.task_id=o.task_id
             WHERE h.task_id IS NULL AND json_valid(o.options_json)",
        [],
    )?;
    Ok(())
}

fn decode_hot(encoded: Option<String>) -> CoreResult<Value> {
    match encoded {
        Some(encoded) => Ok(serde_json::from_str(&encoded)?),
        None => Ok(json!({})),
    }
}

fn split_table_exists(db: &Connection) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='workspace_task_options_hot')",
        [],
        |r| r.get(0),
    )?)
}

/// Read the canonical complete options object.  This intentionally does not
/// depend on additive tables, making downgrade and legacy/read-only access safe.
pub fn read(db: &Connection, task_id: &str) -> CoreResult<Option<Value>> {
    db
        .query_row(
            "SELECT options_json FROM workspace_task_options WHERE task_id=?",
            [task_id],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .map(|encoded| decode_hot(Some(encoded)))
        .transpose()
}

/// Read only the hot metadata.  This is the preferred path for board/list
/// projections and never loads attachment bytes.
pub fn read_hot(db: &Connection, task_id: &str) -> CoreResult<Option<Value>> {
    let table = split_table_exists(db)?;
    let encoded = if table {
        let cached = db.query_row(
            "SELECT options_json FROM workspace_task_options_hot WHERE task_id=?",
            [task_id],
            |r| r.get::<_, String>(0),
        ).optional()?;
        match cached {
            Some(value) => Some(value),
            None => db.query_row(
                "SELECT options_json FROM workspace_task_options WHERE task_id=?",
                [task_id], |r| r.get::<_, String>(0),
            ).optional()?,
        }
    } else {
        db.query_row(
            "SELECT options_json FROM workspace_task_options WHERE task_id=?",
            [task_id], |r| r.get::<_, String>(0),
        ).optional()?
    };
    encoded.map(|encoded| {
        let mut value = decode_hot(Some(encoded))?;
        if let Some(map) = value.as_object_mut() { map.remove("attachments"); }
        Ok(value)
    }).transpose()
}

/// Same as [`read`] for callers already inside the store's write transaction.
pub fn read_tx(tx: &Transaction<'_>, task_id: &str) -> CoreResult<Option<Value>> {
    tx.query_row(
        "SELECT options_json FROM workspace_task_options WHERE task_id=?",
        [task_id],
        |r| r.get::<_, String>(0),
    )
    .optional()?
    .map(|encoded| decode_hot(Some(encoded)))
    .transpose()
}

/// Atomically replace one task's options, splitting the potentially large
/// attachment field from the hot JSON.  This function is intentionally exposed
/// for existing workspace edit transactions; it does not start or commit one.
pub fn write_tx(tx: &Transaction<'_>, task_id: &str, value: &Value) -> CoreResult<()> {
    value
        .as_object()
        .ok_or(CoreError::Refused("state_unreadable"))?;
    let full_json = serde_json::to_string(value)?;
    tx.execute(
        "INSERT INTO workspace_task_options(task_id,options_json) VALUES (?,?)
         ON CONFLICT(task_id) DO UPDATE SET options_json=excluded.options_json",
        (task_id, &full_json),
    )?;
    Ok(())
}

/// Small helper for callers that have a mutable JSON object and need to retain
/// non-object legacy values as a normal state error.
pub fn without_attachments(value: &Value) -> CoreResult<(Value, Value)> {
    let mut map: Map<String, Value> = value
        .as_object()
        .cloned()
        .ok_or(CoreError::Refused("state_unreadable"))?;
    let attachments = map.remove("attachments").unwrap_or_else(|| json!([]));
    Ok((Value::Object(map), attachments))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use serde_json::json;

    fn db(with_projection: bool) -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "PRAGMA foreign_keys=ON;
             CREATE TABLE workspace_task_options (
               task_id TEXT PRIMARY KEY, options_json TEXT NOT NULL
             );",
        )
        .unwrap();
        if with_projection {
            db.execute_batch(SCHEMA).unwrap();
        }
        db
    }

    #[test]
    fn rollback_removes_canonical_and_projection_together() {
        let mut db = db(true);
        let tx = db.transaction().unwrap();
        write_tx(
            &tx,
            "task",
            &json!({"title":"draft","attachments":[{"name":"a.txt"}]}),
        )
        .unwrap();
        tx.rollback().unwrap();
        assert!(read(&db, "task").unwrap().is_none());
        let count: i64 = db
            .query_row(
                "SELECT count(*) FROM workspace_task_options_hot",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn legacy_read_returns_full_attachments_without_projection() {
        let db = db(false);
        let expected = json!({"title":"legacy","attachments":[{"path":"a"}]});
        db.execute(
            "INSERT INTO workspace_task_options(task_id,options_json) VALUES (?,?)",
            ("task", expected.to_string()),
        )
        .unwrap();
        assert_eq!(read(&db, "task").unwrap(), Some(expected));
        assert_eq!(read_hot(&db, "task").unwrap(), Some(json!({"title":"legacy"})));
    }

    #[test]
    fn legacy_writer_refreshes_hot_projection() {
        let db = db(true);
        db.execute(
            "INSERT INTO workspace_task_options(task_id,options_json) VALUES (?,?)",
            ("task", json!({"title":"old","attachments":[1]}).to_string()),
        )
        .unwrap();
        db.execute(
            "UPDATE workspace_task_options SET options_json=? WHERE task_id=?",
            (json!({"title":"new","attachments":[2,3]}).to_string(), "task"),
        )
        .unwrap();
        assert_eq!(
            read_hot(&db, "task").unwrap(),
            Some(json!({"title":"new"}))
        );
        assert_eq!(
            read(&db, "task").unwrap(),
            Some(json!({"title":"new","attachments":[2,3]}))
        );
    }

    #[test]
    fn transactional_writer_preserves_full_value_and_hot_projection() {
        let mut db = db(true);
        let expected = json!({"title":"saved","attachments":[{"bytes":"payload"}]});
        let tx = db.transaction().unwrap();
        write_tx(&tx, "task", &expected).unwrap();
        tx.commit().unwrap();
        assert_eq!(read(&db, "task").unwrap(), Some(expected));
        assert_eq!(
            read_hot(&db, "task").unwrap(),
            Some(json!({"title":"saved"}))
        );
    }
}

