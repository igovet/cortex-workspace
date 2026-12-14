//! Small, rebuildable read projections over `runtime_events`.
//!
//! These rows are deliberately never an authority: every read checks the event
//! watermark and falls back to the event log when the projection is missing or
//! stale.  Writers may rebuild a task inside their existing event transaction;
//! read-only/legacy opens simply use the fallback.

use crate::CoreResult;
use rusqlite::{Connection, OptionalExtension};

/// Additive format-12 schema.  Installation is owned by the store's normal
/// initialization transaction (read-only opens must not run this SQL).
pub const SQL: &str = r#"
CREATE TABLE IF NOT EXISTS runtime_read_projection (
 task_id TEXT PRIMARY KEY NOT NULL,
 event_id INTEGER NOT NULL,
 continuation_count INTEGER NOT NULL DEFAULT 0,
 latest_continuation_event_id INTEGER,
 latest_continuation_payload TEXT,
 completed_result_count INTEGER NOT NULL DEFAULT 0,
 completed_result_event_id INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS runtime_read_projection_event
 ON runtime_read_projection(event_id, task_id);
CREATE TRIGGER IF NOT EXISTS runtime_read_projection_event_insert
AFTER INSERT ON runtime_events
BEGIN
 INSERT OR IGNORE INTO runtime_read_projection(task_id,event_id)
   SELECT NEW.task_id,0
   WHERE NOT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=NEW.task_id AND id<NEW.id);
 UPDATE runtime_read_projection SET
   event_id=NEW.id,
   continuation_count=continuation_count + CASE WHEN NEW.type='AUTOMATIC_CONTINUATION'
     AND coalesce(json_extract(NEW.payload_json,'$.class'),'technical')='technical'
     AND coalesce(json_extract(NEW.payload_json,'$.strategy'),'')<>'technical_consultation' THEN 1 ELSE 0 END,
   latest_continuation_event_id=CASE WHEN NEW.type='AUTOMATIC_CONTINUATION' THEN NEW.id ELSE latest_continuation_event_id END,
   latest_continuation_payload=CASE WHEN NEW.type='AUTOMATIC_CONTINUATION' THEN NEW.payload_json ELSE latest_continuation_payload END,
   completed_result_count=completed_result_count + CASE WHEN NEW.type='TASK_STATE_CHANGED'
     AND json_extract(NEW.payload_json,'$.state')='COMPLETED'
     AND json_extract(NEW.payload_json,'$.previous') IS NOT 'COMPLETED' THEN 1 ELSE 0 END,
   completed_result_event_id=CASE WHEN NEW.type='TASK_STATE_CHANGED'
     AND json_extract(NEW.payload_json,'$.state')='COMPLETED'
     AND json_extract(NEW.payload_json,'$.previous') IS NOT 'COMPLETED' THEN NEW.id ELSE completed_result_event_id END
 WHERE task_id=NEW.task_id AND NEW.id > event_id
   AND event_id=coalesce((SELECT max(id) FROM runtime_events
                          WHERE task_id=NEW.task_id AND id<NEW.id),0);
END;
CREATE TRIGGER IF NOT EXISTS runtime_read_projection_task_delete
AFTER DELETE ON runtime_tasks
BEGIN
 DELETE FROM runtime_read_projection WHERE task_id=OLD.task_id;
END;
"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Recovery {
    pub continuation_count: i64,
    pub latest_continuation: Option<(i64, String)>,
}

fn available(db: &Connection) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='runtime_read_projection')
          AND EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name='runtime_read_projection_event')
          AND EXISTS(SELECT 1 FROM sqlite_master WHERE type='trigger' AND name='runtime_read_projection_event_insert')
          AND EXISTS(SELECT 1 FROM sqlite_master WHERE type='trigger' AND name='runtime_read_projection_task_delete')",
        [],
        |r| r.get(0),
    )?)
}

/// Return a current projection, or `None` when it is absent/stale.  Callers
/// must use their existing event-log implementation for the latter case.
pub(crate) fn recovery(db: &Connection, task: &str) -> CoreResult<Option<Recovery>> {
    if !available(db)? {
        return Ok(None);
    }
    let max_event: i64 = db.query_row(
        "SELECT coalesce(max(id),0) FROM runtime_events WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    let row = db.query_row(
        "SELECT event_id,continuation_count,latest_continuation_event_id,latest_continuation_payload
         FROM runtime_read_projection WHERE task_id=?",
        [task],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<i64>>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        },
    ).optional()?;
    let Some((watermark, count, latest_id, latest_payload)) = row else {
        return Ok(None);
    };
    if watermark != max_event {
        return Ok(None);
    }
    let latest = match (latest_id, latest_payload) {
        (None, None) => None,
        (Some(id), Some(payload)) => {
            // The projection is trusted only when its cached payload is bound
            // to the indexed event identity, type, task, and exact bytes.
            let event: Option<(String, String)> = db.query_row(
                "SELECT type,payload_json FROM runtime_events WHERE id=? AND task_id=?",
                (id, task), |r| Ok((r.get(0)?, r.get(1)?)),
            ).optional()?;
            match event.as_ref() {
                Some((kind, bytes)) if kind == "AUTOMATIC_CONTINUATION" && bytes == &payload => {}
                _ => return Ok(None),
            }
            Some((id, payload))
        }
        // A partially populated cache row is never authoritative.
        _ => return Ok(None),
    };
    Ok(Some(Recovery { continuation_count: count, latest_continuation: latest }))
}

/// Populate an empty projection once during writable initialization. Existing
/// rows are left alone; subsequent event writes use the SQLite trigger.
pub(crate) fn backfill_once(db: &Connection) -> CoreResult<()> {
    // Repair only affected tasks, preserving healthy rows in a large store.
    db.execute("DELETE FROM runtime_read_projection WHERE task_id NOT IN (SELECT task_id FROM runtime_tasks)", [])?;
    db.execute_batch(
        "INSERT OR REPLACE INTO runtime_read_projection
           (task_id,event_id,continuation_count,latest_continuation_event_id,
            latest_continuation_payload,completed_result_count,completed_result_event_id)
         SELECT t.task_id, coalesce(max(e.id),0),
           (SELECT count(*) FROM runtime_events c WHERE c.task_id=t.task_id
             AND c.type='AUTOMATIC_CONTINUATION'
             AND coalesce(json_extract(c.payload_json,'$.class'),'technical')='technical'
             AND coalesce(json_extract(c.payload_json,'$.strategy'),'')<>'technical_consultation'),
           (SELECT id FROM runtime_events c WHERE c.task_id=t.task_id AND c.type='AUTOMATIC_CONTINUATION' ORDER BY id DESC LIMIT 1),
           (SELECT payload_json FROM runtime_events c WHERE c.task_id=t.task_id AND c.type='AUTOMATIC_CONTINUATION' ORDER BY id DESC LIMIT 1),
           (SELECT count(*) FROM runtime_events c WHERE c.task_id=t.task_id AND c.type='TASK_STATE_CHANGED'
             AND json_extract(c.payload_json,'$.state')='COMPLETED'
             AND json_extract(c.payload_json,'$.previous') IS NOT 'COMPLETED'),
           coalesce((SELECT max(c.id) FROM runtime_events c WHERE c.task_id=t.task_id
             AND c.type='TASK_STATE_CHANGED' AND json_extract(c.payload_json,'$.state')='COMPLETED'
             AND json_extract(c.payload_json,'$.previous') IS NOT 'COMPLETED'),0)
         FROM runtime_tasks t LEFT JOIN runtime_events e ON e.task_id=t.task_id
         WHERE NOT EXISTS (SELECT 1 FROM runtime_read_projection p WHERE p.task_id=t.task_id
                           AND p.event_id=coalesce((SELECT max(x.id) FROM runtime_events x WHERE x.task_id=t.task_id),0)
                           AND p.completed_result_event_id=coalesce((SELECT max(x.id) FROM runtime_events x
                             WHERE x.task_id=t.task_id AND x.type='TASK_STATE_CHANGED'
                               AND json_extract(x.payload_json,'$.state')='COMPLETED'
                               AND json_extract(x.payload_json,'$.previous') IS NOT 'COMPLETED'),0)
                           AND (p.latest_continuation_event_id IS NULL) = (NOT EXISTS
                             (SELECT 1 FROM runtime_events x WHERE x.task_id=t.task_id AND x.type='AUTOMATIC_CONTINUATION'))
                           AND (p.latest_continuation_event_id IS NULL OR
                             p.latest_continuation_event_id=(SELECT max(x.id) FROM runtime_events x
                               WHERE x.task_id=t.task_id AND x.type='AUTOMATIC_CONTINUATION') AND
                             (SELECT x.payload_json FROM runtime_events x WHERE x.id=p.latest_continuation_event_id
                               AND x.task_id=t.task_id AND x.type='AUTOMATIC_CONTINUATION')=p.latest_continuation_payload))
         GROUP BY t.task_id",
    )?;
    Ok(())
}

pub fn completed_result_count(
    db: &Connection,
    task: &str,
    upto: Option<i64>,
) -> CoreResult<Option<u64>> {
    if !available(db)? {
        return Ok(None);
    }
    let row: Option<(i64, i64, i64)> = db.query_row(
        "SELECT completed_result_event_id,completed_result_count,event_id
         FROM runtime_read_projection WHERE task_id=?",
        [task], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    ).optional()?;
    let Some((event_id, count, watermark)) = row else { return Ok(None); };
    // A bounded ordinal is only exact at the projection's snapshot boundary.
    // An unbounded read additionally needs the current event tail to be empty.
    if let Some(upto) = upto {
        if event_id != upto || watermark < upto {
            return Ok(None);
        }
    } else {
        let current: i64 = db.query_row(
            "SELECT coalesce(max(id),0) FROM runtime_events WHERE task_id=?",
            [task], |r| r.get(0),
        )?;
        if watermark != current {
            return Ok(None);
        }
    }
    Ok(Some(count as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE runtime_tasks(task_id TEXT PRIMARY KEY); CREATE TABLE runtime_events(id INTEGER PRIMARY KEY, task_id TEXT, type TEXT, payload_json TEXT);").unwrap();
        db.execute_batch(SQL).unwrap();
        db
    }

    #[test]
    fn rebuild_is_readable_and_stale_rows_fall_back() {
        let db = db();
        db.execute_batch("DROP TRIGGER runtime_read_projection_event_insert;").unwrap();
        db.execute("INSERT INTO runtime_tasks VALUES ('t')", []).unwrap();
        db.execute("INSERT INTO runtime_events VALUES (1,'t','AUTOMATIC_CONTINUATION','{\"class\":\"technical\",\"strategy\":\"retry\"}')", []).unwrap();
        db.execute("INSERT INTO runtime_events VALUES (2,'t','TASK_STATE_CHANGED','{\"state\":\"COMPLETED\",\"previous\":\"VERIFYING\"}')", []).unwrap();
        backfill_once(&db).unwrap();
        // Restore the complete projection schema before exercising trusted reads.
        db.execute_batch(SQL).unwrap();
        assert_eq!(recovery(&db, "t").unwrap().unwrap().continuation_count, 1);
        assert_eq!(completed_result_count(&db, "t", None).unwrap(), Some(1));
        db.execute_batch("DROP TRIGGER runtime_read_projection_event_insert;").unwrap();
        db.execute("INSERT INTO runtime_events VALUES (3,'t','TASK_STATE_CHANGED','{\"state\":\"EXECUTING\",\"previous\":\"COMPLETED\"}')", []).unwrap();
        db.execute_batch(SQL).unwrap();
        assert!(recovery(&db, "t").unwrap().is_none());
        assert!(completed_result_count(&db, "t", None).unwrap().is_none());
    }

    #[test]
    fn deleting_task_removes_projection_row() {
        let db = db();
        db.execute("INSERT INTO runtime_tasks VALUES ('t')", []).unwrap();
        db.execute("INSERT INTO runtime_events VALUES (1,'t','TASK_PROGRESS','{}')", []).unwrap();
        db.execute("DELETE FROM runtime_tasks WHERE task_id='t'", []).unwrap();
        assert!(db.query_row("SELECT 1 FROM runtime_read_projection WHERE task_id='t'", [], |_r| Ok(())).optional().unwrap().is_none());
    }

    #[test]
    fn trigger_advances_projection_without_reader_queries() {
        let db = db();
        db.execute("INSERT INTO runtime_tasks VALUES ('t')", []).unwrap();
        db.execute("INSERT INTO runtime_events VALUES (1,'t','AUTOMATIC_CONTINUATION','{\"strategy\":\"retry\"}')", []).unwrap();
        let row: (i64, i64) = db.query_row("SELECT event_id,continuation_count FROM runtime_read_projection WHERE task_id='t'", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(row, (1, 1));
    }

    #[test]
    fn missing_projection_row_never_jumps_to_fresh() {
        let db = db();
        db.execute("INSERT INTO runtime_tasks VALUES ('t')", []).unwrap();
        db.execute("INSERT INTO runtime_events VALUES (1,'t','TASK_PROGRESS','{}')", []).unwrap();
        db.execute("DELETE FROM runtime_read_projection WHERE task_id='t'", []).unwrap();
        db.execute("INSERT INTO runtime_events VALUES (2,'t','AUTOMATIC_CONTINUATION','{\"strategy\":\"retry\"}')", []).unwrap();
        assert!(recovery(&db, "t").unwrap().is_none());
    }

    #[test]
    fn trigger_gap_keeps_projection_stale() {
        let db = db();
        db.execute("INSERT INTO runtime_tasks VALUES ('t')", []).unwrap();
        db.execute("INSERT INTO runtime_events VALUES (1,'t','TASK_PROGRESS','{}')", []).unwrap();
        db.execute_batch("DROP TRIGGER runtime_read_projection_event_insert;").unwrap();
        db.execute("INSERT INTO runtime_events VALUES (2,'t','AUTOMATIC_CONTINUATION','{\"strategy\":\"retry\"}')", []).unwrap();
        db.execute_batch(SQL).unwrap();
        db.execute("INSERT INTO runtime_events VALUES (3,'t','TASK_PROGRESS','{}')", []).unwrap();
        assert!(recovery(&db, "t").unwrap().is_none());
    }

    #[test]
    fn completed_result_event_id_is_the_completion_event_not_tail() {
        let db = db();
        db.execute("INSERT INTO runtime_tasks VALUES ('t')", []).unwrap();
        db.execute("INSERT INTO runtime_events VALUES (1,'t','TASK_STATE_CHANGED','{\"state\":\"COMPLETED\",\"previous\":\"VERIFYING\"}')", []).unwrap();
        db.execute("INSERT INTO runtime_events VALUES (2,'t','TASK_PROGRESS','{}')", []).unwrap();
        db.execute_batch("DROP TRIGGER runtime_read_projection_event_insert;").unwrap();
        backfill_once(&db).unwrap();
        let id: i64 = db.query_row("SELECT completed_result_event_id FROM runtime_read_projection WHERE task_id='t'", [], |r| r.get(0)).unwrap();
        assert_eq!(id, 1);
    }

    #[test]
    fn incomplete_projection_schema_is_not_trusted() {
        let db = db();
        db.execute("INSERT INTO runtime_tasks VALUES ('t')", []).unwrap();
        db.execute("INSERT INTO runtime_events VALUES (1,'t','TASK_PROGRESS','{}')", []).unwrap();
        db.execute("DROP INDEX runtime_read_projection_event", []).unwrap();
        assert!(recovery(&db, "t").unwrap().is_none());
        assert!(completed_result_count(&db, "t", None).unwrap().is_none());
    }

    #[test]
    fn recovery_rejects_forged_latest_payload() {
        let db = db();
        db.execute("INSERT INTO runtime_tasks VALUES ('t')", []).unwrap();
        db.execute("INSERT INTO runtime_events VALUES (1,'t','AUTOMATIC_CONTINUATION','{\"strategy\":\"retry\"}')", []).unwrap();
        db.execute("UPDATE runtime_read_projection SET latest_continuation_payload='{}' WHERE task_id='t'", []).unwrap();
        assert!(recovery(&db, "t").unwrap().is_none());
    }

    #[test]
    fn backfill_repairs_completion_id_with_current_watermark() {
        let db = db();
        db.execute("INSERT INTO runtime_tasks VALUES ('t')", []).unwrap();
        db.execute("INSERT INTO runtime_events VALUES (1,'t','TASK_STATE_CHANGED','{\"state\":\"COMPLETED\",\"previous\":\"VERIFYING\"}')", []).unwrap();
        db.execute("INSERT INTO runtime_events VALUES (2,'t','TASK_PROGRESS','{}')", []).unwrap();
        db.execute("UPDATE runtime_read_projection SET completed_result_event_id=0 WHERE task_id='t'", []).unwrap();
        db.execute_batch("DROP TRIGGER runtime_read_projection_event_insert;").unwrap();
        backfill_once(&db).unwrap();
        let id: i64 = db.query_row("SELECT completed_result_event_id FROM runtime_read_projection WHERE task_id='t'", [], |r| r.get(0)).unwrap();
        assert_eq!(id, 1);
    }
}

